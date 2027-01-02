//! The broker owns the only copy of each collaboration board. No filesystem
//! transcripts, no shell execution, and no new network listener.
use super::*;
use crate::phone::lock::LockGuard;
use nix::poll::{PollFd, PollFlags, poll};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, Permissions};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread;
use std::time::Instant;

const FRESH: Duration = Duration::from_secs(8);
const FOCUS_IDLE: Duration = Duration::from_secs(30);
const FOCUSED: &str = "another participant has input focus";
// Share one projection across simultaneous mirrors within a display frame.
const COALESCE: Duration = Duration::from_millis(20);
const ENDED: &str = "session ended or pane changed";
const DENIED: &str = "operation not allowed for this role";

pub(in crate::phone::terminal) struct Server(PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Server {
    pub(in crate::phone::terminal) fn start(
        app: wire::App,
        directory: Arc<Directory>,
        stop: Arc<AtomicBool>,
    ) -> RemoteResult<Self> {
        // Local holds the exclusive lifetime lock for the first selected
        // app. One sibling socket covers all apps served by this broker.
        let path = socket_path(app)?;
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
                return Err("unexpected file at session socket".into());
            }
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let guard = Self(path);
        fs::set_permissions(&guard.0, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let hub = Arc::new(Hub {
            broker: app,
            pool: Mutex::default(),
            directory,
            stop,
            rooms: Mutex::default(),
        });
        thread::Builder::new()
            .name("terminal-sessions".into())
            .spawn(move || {
                let mut workers = Vec::<thread::JoinHandle<()>>::new();
                let mut sweep = Instant::now();
                while !hub.stop.load(Ordering::Acquire) {
                    if sweep.elapsed() >= Duration::from_secs(1) {
                        hub.prune();
                        sweep = Instant::now();
                    }
                    let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
                    if !matches!(poll(&mut fds, 500u16), Ok(1)) {
                        continue;
                    }
                    let Ok((mut stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(25));
                        continue;
                    };
                    workers.retain(|w| !w.is_finished());
                    if workers.len() >= 64
                        || !wire::peer(&stream)
                            .is_ok_and(|(uid, _)| uid == unsafe { libc::geteuid() })
                    {
                        continue;
                    }
                    let hub = hub.clone();
                    if let Ok(worker) =
                        thread::Builder::new()
                            .name("session-client".into())
                            .spawn(move || {
                                let _ = hub.serve(&mut stream);
                            })
                    {
                        workers.push(worker);
                    }
                }
            })?;
        Ok(guard)
    }
}

struct Hub {
    broker: wire::App,
    pool: Mutex<pool::Pool>,
    directory: Arc<Directory>,
    stop: Arc<AtomicBool>,
    rooms: Mutex<BTreeMap<String, Arc<Room>>>,
}

struct Room {
    summary: Summary,
    owner: u64,
    input: Arc<AtomicU64>,
    expires: Mutex<Instant>,
    ended: AtomicBool,
    board: Mutex<Board>,
}

struct Member {
    // The latest transition that disabled input for this connection.
    suspended_at: u64,
    name: String,
    role: Role,
}

// Only operations on the same pane serialize. No global catalog lock is
// held while waiting for the UI thread, a relay or a client.
struct Board {
    guard: LockGuard,
    poll: Option<PollBatch>,
    frame: wire::Frame,
    index: Option<Arc<stream::Index>>,
    checked: Option<Instant>,
    proposals: Vec<Proposal>,
    next_proposal: u64,
    proposal_revision: u64,
    members: BTreeMap<u64, Member>,
    sealed: bool,
    next_member: u64,
    focus: InputFocus,
    input_paused: bool,
    writer: Option<u64>,
    revision: u64,
    turn: u64,
}

// While the display sleeps JWM may service IPC once a second. A serialized
// lock query per waiting reader can exceed the five-second client timeout.
// Batch only reads already queued *before* a fresh lock check starts.
// A later request, mutation or phone write always needs a new check.
#[derive(Clone, Copy)]
struct PollBatch {
    started: Instant,
    completed: Instant,
    busy: bool,
}

impl PollBatch {
    fn covers(self, arrived: Instant, now: Instant) -> bool {
        arrived < self.started && now.duration_since(self.completed) < COALESCE
    }
}

// Only shared-session writes are gated. The owner and the paired phone
// retain their usual input paths. An epoch change invalidates pending writes
// without changing the PTY input turn or the proposal history.
#[derive(Default)]
struct InputFocus {
    lease: Option<(u64, Instant)>,
    epoch: u64,
}

impl InputFocus {
    fn holder(&self) -> Option<u64> {
        self.lease.map(|(member, _)| member)
    }

    fn release(&mut self, member: u64) -> bool {
        if self.holder() != Some(member) {
            return false;
        }
        self.lease = None;
        self.epoch += 1;
        true
    }

    fn expire(&mut self, now: Instant) {
        if let Some((member, until)) = self.lease
            && now >= until
        {
            self.release(member);
        }
    }

    fn acquire(&mut self, member: u64, now: Instant) -> Response {
        match self.holder() {
            Some(owner) if owner != member => Response::error(FOCUSED),
            // Acquiring twice is harmless, but cannot keep an idle lease alive.
            Some(_) => Response::Ok,
            None => {
                self.lease = Some((member, now + FOCUS_IDLE));
                self.epoch += 1;
                Response::Ok
            }
        }
    }

    fn admit(&self, member: u64, epoch: u64) -> Result<(), &'static str> {
        if self.holder().is_some_and(|owner| owner != member) {
            return Err(FOCUSED);
        }
        if self.epoch != epoch {
            return Err("input focus changed, review the live pane");
        }
        Ok(())
    }

    fn accepted(&mut self, member: u64, now: Instant) {
        if self.holder() == Some(member) {
            self.lease = Some((member, now + FOCUS_IDLE));
        }
    }
}

struct Participant {
    room: Arc<Room>,
    member: u64,
    role: Role,
    seen: Option<Seen>,
    published: Option<Published>,
    // Independent of the input lease. Writes and history invalidate Seen
    // but do not invalidate a previously delivered set of proposals.
    presence: bool,
    sent_proposals: u64,
    index: Option<Arc<stream::Index>>,
    cursors: VecDeque<String>,
}

// This survives history reads and rejected writes, unlike the write lease.
// Even a pause and resume between polls must cross a read-only frame before
// an already connected editor can receive a new writable grant.
struct Published {
    turn: u64,
    writable: bool,
}

impl Published {
    fn next(previous: Option<&Self>, turn: u64, last_pause: u64, writable: bool) -> Self {
        let missed_pause = previous.is_some_and(|p| p.writable && p.turn < last_pause);
        Self {
            turn,
            writable: writable && !missed_pause,
        }
    }
}

struct Seen {
    revision: u64,
    focus_epoch: u64,
    when: Instant,
    turn: u64,
    alternate: bool,
}

impl Drop for Participant {
    fn drop(&mut self) {
        let mut board = self.room.board.lock().unwrap();
        board.remove(self.member, &self.room.input);
    }
}

fn read(directory: &Directory, pane: &str, owner: u64, known: String) -> wire::Reply {
    directory.bound(
        wire::Request::Read {
            pane: pane.into(),
            known,
            pages: true,
            codex: true,
        },
        Some(owner),
    )
}

impl Hub {
    fn live(&self, room: &Room) -> bool {
        !self.stop.load(Ordering::Acquire)
            && !room.ended.load(Ordering::Acquire)
            && Instant::now() < *room.expires.lock().unwrap()
            && self.directory.owner(&room.summary.pane) == Some(room.owner)
    }

    fn prune(&self) {
        let mut pool = self.pool.lock().unwrap();
        let mut rooms = self.rooms.lock().unwrap();
        rooms.retain(|_, room| self.live(room));
        pool.retain(|id| rooms.contains_key(id));
    }

    fn pool(&self, id: &str, action: pool::Action) -> Response {
        if let pool::Action::Publish { role, peer } = action {
            let Response::Activity(info) = self.control(id, Some(Control::Members), false) else {
                return Response::error(ENDED);
            };
            if info.admission.is_none_or(|a| a.sealed) {
                return Response::error("已锁定接入，请先解锁再发布");
            }
            let mut pool = self.pool.lock().unwrap();
            let Some(room) = self.rooms.lock().unwrap().get(id).cloned() else {
                return Response::error(ENDED);
            };
            let Some(pane) = self
                .directory
                .catalog()
                .1
                .into_iter()
                .find(|p| p.id == room.summary.pane)
            else {
                return Response::error(ENDED);
            };
            if let Err(e) = pool.publish(self.broker, &room.summary, &pane, role, &peer) {
                return Response::error(&e.to_string());
            }
        } else if matches!(action, pool::Action::Withdraw) {
            self.pool.lock().unwrap().withdraw(id);
        }
        Response::Pool {
            status_info: self.pool.lock().unwrap().status(id),
        }
    }

    fn list(&self) -> Catalog {
        self.prune();
        let sessions = self
            .rooms
            .lock()
            .unwrap()
            .values()
            .map(|r| r.summary.clone())
            .collect();
        Catalog {
            panes: self.directory.catalog().1,
            sessions,
            has_activity: true,
            has_controls: true,
            has_admission: true,
            has_writer: true,
        }
    }

    fn control(&self, id: &str, action: Option<Control>, detailed: bool) -> Response {
        let Some(room) = self.rooms.lock().unwrap().get(id).cloned() else {
            return Response::error(ENDED);
        };
        let mut board = room.board.lock().unwrap();
        if !self.live(&room) || !board.unlocked(&room) || !self.live(&room) {
            return Response::error(ENDED);
        }
        let mut expires = room.expires.lock().unwrap();
        let now = Instant::now();
        if now >= *expires {
            return Response::error(ENDED);
        }
        board.focus.expire(now);
        match action {
            Some(Control::Pause | Control::Resume) => {
                if room.summary.role != Role::Edit {
                    return Response::error("only edit sessions can pause or resume input");
                }
                let paused = matches!(action, Some(Control::Pause));
                let writer = board.writer;
                board.set_input(&room.input, paused, writer);
            }
            Some(Control::Assign { member }) => {
                if !detailed
                    || room.summary.role != Role::Edit
                    || board
                        .members
                        .get(&member)
                        .is_none_or(|m| m.role != Role::Edit)
                {
                    return Response::error("只能指定当前在线且有编辑权限的连接");
                }
                let paused = board.input_paused;
                board.set_input(&room.input, paused, Some(member));
            }
            Some(Control::ClearWriter) => {
                if !detailed || room.summary.role != Role::Edit {
                    return Response::error("仅编辑会话可取消指定主笔");
                }
                let paused = board.input_paused;
                board.set_input(&room.input, paused, None);
            }
            Some(Control::Extend { minutes }) => {
                if !(1..=1440).contains(&minutes)
                    || *expires - now + Duration::from_secs(60 * minutes)
                        > Duration::from_secs(86400)
                {
                    return Response::error("续时后剩余时间不能超过 24 小时");
                }
                *expires += Duration::from_secs(60 * minutes);
            }
            Some(Control::Seal { sealed }) => board.sealed = sealed,
            Some(Control::Remove { member }) => {
                if !board.sealed {
                    return Response::error("请先锁定接入，防止成员自动重连");
                }
                if !board.remove(member, &room.input) {
                    return Response::error("此连接已离开，请刷新成员列表");
                }
            }
            Some(Control::Inspect | Control::Members) | None => {}
        }
        Response::Activity(Activity {
            id: room.summary.id.clone(),
            members: board.members.values().map(|m| m.name.clone()).collect(),
            focus: board
                .focus
                .holder()
                .map(|member| board.members[&member].name.clone()),
            proposal_count: board.proposals.len(),
            remaining_seconds: Some(expires.saturating_duration_since(now).as_secs()),
            input_paused: action.is_some().then_some(board.input_paused),
            admission: (detailed
                || matches!(
                    action,
                    Some(Control::Members | Control::Seal { .. } | Control::Remove { .. })
                ))
            .then(|| Admission {
                sealed: board.sealed,
                writer: if detailed { board.writer } else { None },
                connections: board
                    .members
                    .iter()
                    .map(|(&member, m)| ConnectionInfo {
                        member,
                        name: m.name.clone(),
                        role: m.role,
                        focused: board.focus.holder() == Some(member),
                    })
                    .collect(),
            }),
        })
    }

    fn share(&self, pane: String, title: String, role: Role, minutes: u64) -> Response {
        if !label(&title, 96) || !(1..=1440).contains(&minutes) || !wire::valid_pane(&pane) {
            return Response::error(
                "invalid pane, title (1–96 bytes) or duration (1–1440 minutes)",
            );
        }
        let Some(owner) = self.directory.owner(&pane) else {
            return Response::error(ENDED);
        };
        let Ok(guard) = LockGuard::detect() else {
            return Response::error("unlock the desktop to share");
        };
        let frame = match read(&self.directory, &pane, owner, String::new()) {
            wire::Reply::Frame { frame } => frame,
            wire::Reply::Busy => return Response::error(BUSY),
            _ => return Response::error(ENDED),
        };
        if role == Role::Edit && !frame.writable {
            return Response::error("pane is read-only, check the app and broker input grants");
        }
        self.prune();
        let mut rooms = self.rooms.lock().unwrap();
        if rooms.values().any(|r| r.summary.pane == pane) {
            return Response::error("pane already shared, stop the existing session first");
        }
        if rooms.len() >= wire::MAX_PANES {
            return Response::error("session limit reached");
        }
        let id = format!("{:032x}", rand::random::<u128>());
        let summary = Summary {
            id: id.clone(),
            pane,
            title,
            role,
        };
        let Some(input) = self.directory.track_input(&summary.pane, owner) else {
            return Response::error(ENDED);
        };
        let room = Arc::new(Room {
            summary: summary.clone(),
            input,
            owner,
            expires: Mutex::new(Instant::now() + Duration::from_secs(60 * minutes)),
            ended: AtomicBool::new(false),
            board: Mutex::new(Board {
                guard,
                poll: None,
                frame,
                index: None,
                checked: Some(Instant::now()),
                proposals: vec![],
                next_proposal: 1,
                proposal_revision: 0,
                members: BTreeMap::new(),
                sealed: false,
                next_member: 1,
                focus: InputFocus::default(),
                input_paused: false,
                writer: None,
                revision: 0,
                turn: 0,
            }),
        });
        rooms.insert(id, room);
        Response::Shared(summary)
    }

    fn preview(&self, pane: &str) -> Response {
        let Some(owner) = self.directory.owner(pane) else {
            return Response::error(ENDED);
        };
        if LockGuard::detect().is_err() {
            return Response::error("unlock the desktop to inspect a pane");
        }
        match read(&self.directory, pane, owner, String::new()) {
            wire::Reply::Frame { frame } => Response::Preview { frame },
            wire::Reply::Busy => Response::error(BUSY),
            _ => Response::error(ENDED),
        }
    }

    fn stop(&self, id: &str) -> Response {
        let Some(room) = self.rooms.lock().unwrap().remove(id) else {
            return Response::error(ENDED);
        };
        room.ended.store(true, Ordering::Release);
        // Wait for a previously admitted write before acknowledging stop.
        drop(room.board.lock().unwrap());
        self.pool.lock().unwrap().withdraw(id);
        Response::Ok
    }

    fn join(&self, id: &str, name: String, role: Role) -> Result<Participant, &'static str> {
        if !label(&name, 48) {
            return Err("participant name required (max 48 bytes)");
        }
        let room = self.rooms.lock().unwrap().get(id).cloned().ok_or(ENDED)?;
        let role = room.summary.role.min(role);
        let member = {
            let mut board = room.board.lock().unwrap();
            if !self.live(&room) {
                return Err(ENDED);
            }
            if board.sealed {
                return Err("源端已锁定接入，暂不接受新连接");
            }
            if board.members.len() >= MAX_PEOPLE {
                return Err("session full");
            }
            let member = board.next_member;
            board.next_member += 1;
            board.members.insert(
                member,
                Member {
                    name,
                    role,
                    suspended_at: 0,
                },
            );
            board.revision += 1;
            member
        };
        Ok(Participant {
            member,
            role,
            room,
            seen: None,
            published: None,
            presence: false,
            sent_proposals: 0,
            index: None,
            cursors: VecDeque::new(),
        })
    }

    fn serve(&self, stream: &mut UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(12)))?;
        stream.set_write_timeout(Some(Duration::from_secs(4)))?;
        let mut participant: Option<Participant> = None;
        while !self.stop.load(Ordering::Acquire) {
            let request = wire::receive(stream, wire::MAX_REQUEST)?;
            let polling = matches!(request, Request::Poll { .. });
            let response = if let Some(person) = &mut participant {
                person.handle(self, request)
            } else {
                match request {
                    Request::List => Response::Catalog(self.list()),
                    Request::Pool { id, action } => self.pool(&id, action),
                    Request::Activity { id } => self.control(&id, None, false),
                    Request::Control { id, action } => self.control(&id, Some(action), false),
                    Request::Manage { id, action } => self.control(&id, Some(action), true),
                    Request::Preview { pane } => self.preview(&pane),
                    // The local owner can clear a proposal even on a
                    // propose-only board, without enabling PTY input.
                    Request::Dismiss { id, proposal } => {
                        let room = self.rooms.lock().unwrap().get(&id).cloned();
                        let Some(room) = room else {
                            return wire::send(stream, &Response::error(ENDED), wire::MAX_REPLY);
                        };
                        let mut board = room.board.lock().unwrap();
                        if !self.live(&room) || !board.unlocked(&room) {
                            Response::error(ENDED)
                        } else {
                            board.resolve(proposal)
                        }
                    }
                    Request::Share {
                        pane,
                        title,
                        role,
                        minutes,
                    } => self.share(pane, title, role, minutes),
                    Request::Stop { id } => self.stop(&id),
                    Request::Join { id, name, role } => match self.join(&id, name, role) {
                        Ok(mut person) => {
                            let state = person.initial_state(self);
                            if matches!(state, Response::State(_)) {
                                participant = Some(person);
                            }
                            state
                        }
                        Err(message) => Response::error(message),
                    },
                    _ => Response::error("join a session first"),
                }
            };
            wire::send(stream, &response, wire::MAX_REPLY)?;
            // A stop can race the reply to a successful poll or write.
            // Keep the connection until the next poll can report revocation
            // explicitly. Every operation independently checks the grant.
            if participant.is_none() || (polling && matches!(response, Response::Error { .. })) {
                break;
            }
        }
        Ok(())
    }
}

enum RefreshError {
    Busy,
    Ended,
}

impl Board {
    // Match only the monotonically allocated number in this room. Removal
    // and ordinary disconnect can race, and must release focus exactly once.
    fn remove(&mut self, member: u64, input: &AtomicU64) -> bool {
        if self.members.remove(&member).is_none() {
            return false;
        }
        self.focus.release(member);
        if self.writer == Some(member) {
            // A reconnect has a new member number. Never hand input to
            // another editor (even one with the same name) on disconnect.
            self.set_input(input, true, None);
        }
        self.revision += 1;
        true
    }

    fn set_input(&mut self, input: &AtomicU64, paused: bool, writer: Option<u64>) {
        if self.input_paused == paused && self.writer == writer {
            return;
        }
        // Retire one-shot commands and displayed grants under the same board
        // lock as writes. A handoff between two polls must still be visible.
        let turn = input.fetch_add(1, Ordering::Release) + 1;
        self.input_paused = paused;
        self.writer = writer;
        self.poll = None;
        self.checked = None;
        for (&id, member) in &mut self.members {
            if paused || writer.is_some_and(|w| id != w) {
                member.suspended_at = turn;
            }
        }
        if let Some(id) = self.focus.holder() {
            self.focus.release(id);
        }
    }

    fn allows_input(&self, id: u64) -> bool {
        !self.input_paused && self.writer.is_none_or(|w| w == id)
    }

    fn unlocked(&mut self, room: &Room) -> bool {
        self.poll = None;
        if self.guard.check().is_ok() {
            return true;
        }
        room.ended.store(true, Ordering::Release);
        false
    }

    fn proposals_changed(&mut self) {
        self.revision += 1;
        self.proposal_revision = self.revision;
    }

    fn resolve(&mut self, id: u64) -> Response {
        let Some(i) = self.proposals.iter().position(|p| p.id == id) else {
            return Response::error("proposal no longer available");
        };
        self.proposals.remove(i);
        self.proposals_changed();
        Response::Ok
    }

    fn refresh(&mut self, hub: &Hub, room: &Room, force: bool) -> Result<(), RefreshError> {
        // Never attach a newer input turn to an older cached projection.
        let turn = room.input.load(Ordering::Acquire);
        if !force && self.turn == turn && self.checked.is_some_and(|t| t.elapsed() < COALESCE) {
            return Ok(());
        }
        match read(
            &hub.directory,
            &room.summary.pane,
            room.owner,
            self.frame.revision.clone(),
        ) {
            wire::Reply::Unchanged => (),
            wire::Reply::Frame { frame } if frame.generation == self.frame.generation => {
                self.index = None;
                self.frame = frame
            }
            wire::Reply::Busy => return Err(RefreshError::Busy),
            _ => {
                room.ended.store(true, Ordering::Release);
                return Err(RefreshError::Ended);
            }
        }
        self.turn = turn;
        self.checked = Some(Instant::now());
        Ok(())
    }
}

impl Participant {
    // A native frontend can briefly be busy publishing its grid, especially
    // when several mirrors arrive together. Only retry this first read, never
    // a write. Release the board between attempts and recheck the grant.
    fn initial_state(&mut self, hub: &Hub) -> Response {
        let started = Instant::now();
        loop {
            let state = self.handle(
                hub,
                Request::Poll {
                    known: String::new(),
                },
            );
            if !matches!(state, Response::Busy) || started.elapsed() >= Duration::from_secs(1) {
                return state;
            }
            thread::sleep(Duration::from_millis(60));
        }
    }

    fn remember(&mut self, cursor: &str) {
        if !cursor.is_empty() && !self.cursors.iter().any(|c| c == cursor) {
            if self.cursors.len() >= 1024 {
                self.cursors.pop_front();
            }
            self.cursors.push_back(cursor.to_owned());
        }
    }

    fn project(
        &mut self,
        board: &mut Board,
        room: &Room,
        known: &str,
        incremental: bool,
        force_reply: bool,
    ) -> Response {
        // Keep the write lease live, but do not resend up to 32 KiB of
        // proposals to every idle guest five times per second.
        let published = Published::next(
            self.published.as_ref(),
            board.turn,
            board.members[&self.member].suspended_at,
            self.role == Role::Edit && board.frame.writable && board.allows_input(self.member),
        );
        let writable = published.writable;
        let send_frame = known != board.frame.revision
            || self
                .published
                .as_ref()
                .is_none_or(|p| p.writable != writable);
        // Compute each screen index once, only for opted-in readers.
        // Keep each participant's own baseline across skipped polls.
        let previous_index = self.index.take();
        if incremental {
            self.index = Some(
                board
                    .index
                    .get_or_insert_with(|| Arc::new(stream::Index::new(&board.frame)))
                    .clone(),
            );
        }
        if !force_reply
            && let Some(previous) = &mut self.seen
            && !send_frame
            && previous.turn == board.turn
            && previous.revision == board.revision
            && previous.focus_epoch == board.focus.epoch
        {
            previous.when = Instant::now();
            return Response::Unchanged;
        }
        let proposals_changed = self.sent_proposals != board.proposal_revision;
        self.sent_proposals = board.proposal_revision;
        self.remember(&board.frame.history_cursor);
        self.seen = Some(Seen {
            revision: board.revision,
            focus_epoch: board.focus.epoch,
            when: Instant::now(),
            turn: board.turn,
            alternate: board.frame.alternate,
        });
        // A static PTY keeps its revision across a permission change.
        // Send the new effective grant even after a history request or busy poll.
        self.published = Some(published);
        let members = board.members.values().map(|m| m.name.clone()).collect();
        let focus = board.focus.holder().map(|member| Focus {
            holder: board.members[&member].name.clone(),
            mine: member == self.member,
        });
        if let Some(index) = &self.index {
            let (frame, slots) = if send_frame {
                let (mut frame, slots) =
                    index.encode(&board.frame, known, previous_index.as_deref());
                frame.writable = writable;
                (Some(frame), slots)
            } else {
                (None, vec![])
            };
            return Response::Update(stream::Update {
                id: room.summary.id.clone(),
                base: known.to_owned(),
                presence: self.presence.then(|| Presence {
                    member: self.member,
                    writer: board.writer.map(|member| Writer {
                        member,
                        name: board.members[&member].name.clone(),
                    }),
                    paused: board.input_paused,
                }),
                members,
                focus,
                turn: board.turn,
                proposals: proposals_changed.then(|| board.proposals.clone()),
                frame,
                slots,
            });
        }
        let frame = send_frame.then(|| {
            let mut frame = board.frame.clone();
            frame.writable = writable;
            frame
        });
        Response::State(State {
            id: room.summary.id.clone(),
            title: room.summary.title.clone(),
            presence: None,
            role: self.role,
            members,
            focus,
            turn: board.turn,
            proposals: board.proposals.clone(),
            frame,
        })
    }

    fn handle(&mut self, hub: &Hub, request: Request) -> Response {
        let room = self.room.clone();
        let arrived = Instant::now();
        let mut board = room.board.lock().unwrap();
        // An owner removal fences every operation including history and
        // combined writes, even if the client kept its socket open.
        if !board.members.contains_key(&self.member) {
            return Response::error(ENDED);
        }
        let started = Instant::now();
        let batch = board.poll.filter(|poll| {
            matches!(request, Request::Poll { .. })
                && poll.covers(arrived, started)
                && board.turn == room.input.load(Ordering::Acquire)
        });
        if !hub.live(&room) || (batch.is_none() && !board.unlocked(&room)) {
            return Response::error(ENDED);
        }
        let admitted = Instant::now();
        if !hub.live(&room) {
            return Response::error(ENDED);
        }
        board.focus.expire(admitted);
        // Normalize before *any* permission, pause, focus or freshness check.
        let (request, sync) = match request {
            Request::WriteSync {
                base,
                input,
                turn,
                generation,
                alternate,
            } => {
                if !stream::valid_revision(&base)
                    || self
                        .index
                        .as_ref()
                        .is_none_or(|index| !index.matches(&base))
                {
                    return Response::error("invalid frame revision");
                }
                (
                    Request::Write {
                        input,
                        turn,
                        generation,
                        alternate,
                    },
                    Some(base),
                )
            }
            request => (request, None),
        };
        match request {
            Request::Poll { known } => {
                let presence = stream::presence_probe(&known);
                let probe = stream::sync_probe(&known) || (presence && !self.presence);
                let base = stream::local_base(&known);
                let known = base.unwrap_or(&known);
                let refreshed = match batch {
                    Some(poll) if poll.busy => Err(RefreshError::Busy),
                    Some(_) => Ok(()),
                    None => {
                        let result = board.refresh(hub, &room, known.is_empty());
                        board.poll = Some(PollBatch {
                            started,
                            completed: Instant::now(),
                            busy: matches!(result, Err(RefreshError::Busy)),
                        });
                        result
                    }
                };
                if !hub.live(&room) {
                    return Response::error(ENDED);
                }
                if let Err(response) = refreshed {
                    self.seen = None;
                    return match response {
                        RefreshError::Busy => Response::Busy,
                        RefreshError::Ended => Response::error(ENDED),
                    };
                }
                self.presence = presence;
                self.project(&mut board, &room, known, base.is_some(), probe)
            }
            Request::History { cursor } => {
                self.seen = None;
                if !self.cursors.contains(&cursor) {
                    return Response::error("unknown history cursor");
                }
                match hub.directory.bound(
                    wire::Request::History {
                        pane: room.summary.pane.clone(),
                        generation: board.frame.generation,
                        cursor,
                    },
                    Some(room.owner),
                ) {
                    wire::Reply::History(page) => {
                        self.remember(&page.cursor);
                        Response::History(page)
                    }
                    wire::Reply::Busy => Response::error(BUSY),
                    _ => Response::error("history expired, return to live"),
                }
            }
            Request::Propose { text, turn } if self.role >= Role::Propose => {
                if turn > board.turn || !draft(&text) {
                    return Response::error("invalid proposal or turn (1–4000 bytes)");
                }
                if board.proposals.len() >= MAX_PROPOSALS
                    || board.proposals.iter().map(|p| p.text.len()).sum::<usize>() + text.len()
                        > MAX_DRAFTS_BYTES
                {
                    return Response::error("board full, resolve a proposal first");
                }
                let id = board.next_proposal;
                board.next_proposal += 1;
                board.proposals_changed();
                let author = board.members[&self.member].name.clone();
                board.proposals.push(Proposal {
                    id,
                    author,
                    text,
                    turn,
                });
                Response::Ok
            }
            Request::Resolve { id } if self.role == Role::Edit => board.resolve(id),
            Request::Focus { acquire: true } | Request::Write { .. }
                if self.role == Role::Edit
                    && (!board.allows_input(self.member)
                        || self.published.as_ref().is_none_or(|p| {
                            !p.writable || p.turn < board.members[&self.member].suspended_at
                        })) =>
            {
                if !board.input_paused && board.writer.is_some_and(|w| w != self.member) {
                    Response::error("当前仅指定主笔可以输入")
                } else {
                    Response::error("源端已暂停共享输入")
                }
            }
            Request::Focus { acquire } if self.role == Role::Edit => {
                if acquire {
                    if !board.frame.writable {
                        return Response::error("pane is read-only");
                    }
                    board.focus.acquire(self.member, Instant::now())
                } else if board.focus.release(self.member) {
                    Response::Ok
                } else {
                    Response::error("you do not hold input focus")
                }
            }
            Request::Write {
                input,
                turn,
                generation,
                alternate,
            } if self.role == Role::Edit => {
                let Some(seen) = self.seen.take() else {
                    return Response::error("refresh before writing");
                };
                if let Err(message) = board.focus.admit(self.member, seen.focus_epoch) {
                    return Response::error(message);
                }
                if !shared_input(&input) {
                    return Response::error("send one line, named key or supported chord");
                }
                if turn != board.turn
                    || turn != room.input.load(Ordering::Acquire)
                    || seen.turn != turn
                    || seen.alternate != alternate
                    || seen.when.elapsed() > FRESH
                    || generation != board.frame.generation
                {
                    return Response::error("stale turn or view, review the live pane");
                }
                if let Err(response) = board.refresh(hub, &room, true) {
                    return match response {
                        RefreshError::Busy => Response::error(BUSY),
                        RefreshError::Ended => Response::error(ENDED),
                    };
                }
                if !hub.live(&room) || !board.frame.writable || board.frame.alternate != alternate {
                    return Response::error("pane or input permission changed");
                }
                let chord = matches!(input, wire::Input::Chord { .. });
                let reply = hub.directory.bound_in_turn(
                    wire::Request::Write {
                        pane: room.summary.pane.clone(),
                        generation,
                        input,
                    },
                    Some(room.owner),
                    Some((room.input.clone(), turn)),
                );
                board.checked = None;
                match reply {
                    wire::Reply::Accepted => {
                        board.focus.accepted(self.member, Instant::now());
                        // One admission, one write, one receipt. Return an immediate
                        // projection only within this display frame. Never transfer
                        // this check to a future poll or a different connection.
                        if let Some(base) = sync
                            && admitted.elapsed() < COALESCE
                            && hub.live(&room)
                            && board.refresh(hub, &room, true).is_ok()
                            && admitted.elapsed() < COALESCE
                            && hub.live(&room)
                        {
                            return self.project(&mut board, &room, &base, true, true);
                        }
                        // A busy/slow pane must not turn a successful write into
                        // a retry. The ordinary poll will check the lock again.
                        Response::Ok
                    }
                    wire::Reply::Unconfirmed => {
                        Response::error("input unconfirmed, check the pane and do not replay")
                    }
                    _ if turn != room.input.load(Ordering::Acquire) => {
                        Response::error("stale turn, review the live pane")
                    }
                    wire::Reply::Busy => Response::error(BUSY),
                    wire::Reply::Invalid if chord => {
                        Response::error("源窗格不支持此组合键，未发送")
                    }
                    _ => Response::error("input refused, review the live pane"),
                }
            }
            _ => Response::error(DENIED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_pause_between_polls_still_retires_the_displayed_grant() {
        let old = Published::next(None, 5, 0, true);
        let skipped = Published::next(Some(&old), 7, 6, true);
        assert!(old.writable && !skipped.writable);
        assert!(Published::next(Some(&skipped), 7, 6, true).writable);
        assert!(Published::next(None, 7, 6, true).writable);
        assert!(!Published::next(Some(&old), 6, 6, false).writable);
        assert!(!Published::next(Some(&skipped), 7, 6, false).writable);
    }

    #[test]
    fn only_queued_readers_can_share_an_in_flight_lock_query() {
        let first = Instant::now();
        let started = first + Duration::from_millis(100);
        let completed = started + Duration::from_secs(1);
        let batch = PollBatch {
            started,
            completed,
            busy: false,
        };
        assert!(batch.covers(first, completed));
        assert!(!batch.covers(started, completed));
        assert!(!batch.covers(started + Duration::from_millis(1), completed));
        assert!(!batch.covers(first, completed + COALESCE));
    }

    #[test]
    fn focus_belongs_to_one_connection_and_invalidates_writes_across_transitions() {
        let mut focus = InputFocus::default();
        let now = Instant::now();
        let before = focus.epoch;
        assert!(focus.admit(1, before).is_ok() && focus.admit(2, before).is_ok());
        assert!(matches!(focus.acquire(1, now), Response::Ok));
        let held = focus.epoch;
        assert!(focus.admit(1, before).is_err());
        assert!(focus.admit(1, held).is_ok());
        assert_eq!(focus.admit(2, held), Err(FOCUSED));
        assert!(matches!(focus.acquire(2, now), Response::Error { .. }));
        assert!(!focus.release(2));
        assert_eq!(focus.holder(), Some(1));
        assert!(focus.release(1));
        assert!(focus.admit(1, held).is_err());
        assert!(focus.admit(2, before).is_err());
        assert!(focus.admit(2, held).is_err());
        assert!(focus.admit(2, focus.epoch).is_ok());
    }

    #[test]
    fn only_a_successful_owners_write_renews_until_the_idle_deadline() {
        let mut focus = InputFocus::default();
        let start = Instant::now();
        let last = start + Duration::from_secs(12);
        let check = start + FOCUS_IDLE;
        assert!(matches!(focus.acquire(1, start), Response::Ok));
        let held = focus.epoch;
        focus.accepted(1, last);
        focus.expire(check);
        assert_eq!(focus.holder(), Some(1));
        assert!(matches!(focus.acquire(1, check), Response::Ok));
        focus.accepted(2, check);
        focus.expire(last + FOCUS_IDLE);
        assert_eq!(focus.holder(), None);
        assert!(focus.admit(1, held).is_err());
        assert!(matches!(focus.acquire(2, last + FOCUS_IDLE), Response::Ok));
    }
}
