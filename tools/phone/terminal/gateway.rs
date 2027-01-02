//! Single-owner API. A fresh, acknowledged view of the same PTY is required
//! for every input sequence. Neither the gateway nor the browser retries input.
use super::{Directory, access, device, wire};
use crate::phone::{
    http::Request,
    session::{Grant, IDLE, Pair, Reply, SESSION_LIMIT},
};
use crate::picker_ui::PhoneWindow;
use jwm::remote::RemoteResult;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const VIEW_LEASE: Duration = Duration::from_secs(8);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    machine: String,
    pane: String,
    view: u32,
    #[serde(default)]
    known: String,
    #[serde(default)]
    delta: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    machine: String,
    pane: String,
    view: u32,
    generation: u32,
    cursor: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    machine: String,
    pane: String,
    view: u32,
    seq: u32,
    generation: u32,
    // Older clients omit this hint. The terminal owner independently
    // checks the last frame against the buffer still attached at dispatch.
    alternate: Option<bool>,
    input: wire::Input,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    machine: String,
    revision: u32,
    seq: u32,
    target: wire::OpenTarget,
    start: wire::Start,
}

#[derive(Serialize)]
struct Machine<'a> {
    id: &'a str,
    online: bool,
    panes: Vec<wire::Pane>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    windows: Vec<wire::App>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tabs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chords: Vec<String>,
}

#[derive(Serialize)]
struct Catalog<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<u32>,
    machines: Vec<Machine<'a>>,
}

#[derive(Default)]
struct CatalogCursor {
    revision: u32,
    // Gateway machines have a fixed order for the life of a grant.
    stamps: Vec<u64>,
}

#[derive(PartialEq, Eq)]
enum ViewState {
    Active,
    Interrupted,
    Retired,
}

struct View {
    id: u32,
    machine: String,
    pane: String,
    state: ViewState,
    owner: Option<u64>,
    frame: Option<Seen>,
    history: HistoryWalk,
}

impl View {
    fn retire(&mut self) {
        self.state = ViewState::Retired;
        self.frame = None;
        self.history = HistoryWalk::default();
    }
}

// Only retain continuation tokens issued to this view and generation, never
// the contents. A bounded set lets a small phone discard and re-fetch pages.
#[derive(Default)]
struct HistoryWalk {
    generation: u32,
    cursors: VecDeque<String>,
    reviewing: bool,
}

impl HistoryWalk {
    fn live(&mut self, frame: &wire::Frame) {
        if self.generation != frame.generation || frame.history_cursor.is_empty() {
            self.cursors.clear();
        }
        self.generation = frame.generation;
        if self.cursors.back() != Some(&frame.history_cursor) {
            self.remember(&frame.history_cursor);
        }
        // A visible phone frame may have one newer poll already in flight
        // as the user begins scrolling. Allow either continuation.
        while self.cursors.len() > 2 {
            self.cursors.pop_front();
        }
    }

    fn remember(&mut self, cursor: &str) {
        if cursor.is_empty() {
            return;
        }
        if let Some(i) = self.cursors.iter().position(|old| old == cursor) {
            self.cursors.remove(i);
        }
        if self.cursors.len() == 1024 {
            self.cursors.pop_front();
        }
        self.cursors.push_back(cursor.into());
    }
}

struct Seen {
    codex: Option<wire::CodexView>,
    rows: RowIndex,
    generation: u32,
    alternate: bool,
    revision: String,
    writable: bool,
    updated: Instant,
}

// Keep only fingerprints for one acknowledged view. A line that scrolls
// upwards can still refer to its old position. No screen text is cached here.
type RowIndex = BTreeMap<[u8; 32], usize>;

#[derive(Serialize)]
#[serde(untagged)]
enum Row<'a> {
    Previous(usize),
    Fresh(&'a [wire::Run]),
}

#[derive(Serialize)]
struct DeltaFrame<'a> {
    rows: Vec<Row<'a>>,
    cols: usize,
    history: usize,
    alternate: bool,
    generation: u32,
    writable: bool,
    revision: &'a str,
    clipped: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    history_cursor: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex: Option<&'a wire::CodexView>,
}

#[derive(Serialize)]
struct Delta<'a> {
    status: &'static str,
    base: &'a str,
    frame: DeltaFrame<'a>,
}

pub(super) fn row_digest(row: &[wire::Run], scratch: &mut Vec<u8>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    // Hash exactly the tuples sent on a full refresh, including colours,
    // decorations and the cursor. Runs contain only strings and integers.
    scratch.clear();
    serde_json::to_writer(&mut *scratch, row).expect("serializing runs into a Vec cannot fail");
    Sha256::digest(scratch).into()
}

fn index_rows(frame: &wire::Frame, base: Option<&Seen>) -> Result<(RowIndex, Option<Reply>), u16> {
    let mut index = RowIndex::new();
    let mut rows = Vec::with_capacity(frame.rows.len());
    let mut saved = 0;
    let mut bytes = Vec::new();
    for (i, row) in frame.rows.iter().enumerate() {
        if !row.is_empty() {
            let key = row_digest(row, &mut bytes);
            index.insert(key, i);
            if let Some(old) = base.and_then(|seen| seen.rows.get(&key)) {
                rows.push(Row::Previous(*old));
                saved += bytes.len().saturating_sub(3); // at most 160 rows
                continue;
            }
        }
        rows.push(Row::Fresh(row));
    }
    let patch = if let Some(seen) = base.filter(|_| saved > 64) {
        Some(json(Delta {
            status: "delta",
            base: &seen.revision,
            frame: DeltaFrame {
                rows,
                cols: frame.cols,
                history: frame.history,
                alternate: frame.alternate,
                generation: frame.generation,
                writable: frame.writable,
                revision: &frame.revision,
                clipped: frame.clipped,
                history_cursor: &frame.history_cursor,
                codex: frame.codex.as_deref(),
            },
        })?)
    } else {
        None
    };
    Ok((index, patch))
}

pub(in crate::phone) struct Gateway {
    pub(super) window: Option<PhoneWindow>,
    pub(super) relayed: bool,
    pub(super) automatic: Option<access::Service>,
    pub(in crate::phone) interrupted: Arc<AtomicBool>,
    grant: Grant,
    device: Option<device::Device>,
    checked: Instant,
    machines: BTreeMap<String, Arc<Directory>>,
    catalog: CatalogCursor,
    allow_input: bool,
    view: Option<View>,
    last_seq: u32,
}

fn json(value: impl Serialize) -> Result<Reply, u16> {
    serde_json::to_vec(&value).map(Reply::Json).map_err(|_| 500)
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, u16> {
    serde_json::from_slice(bytes).map_err(|_| 400)
}

impl Gateway {
    pub(super) fn new(
        pin: String,
        device: Option<device::Device>,
        machines: BTreeMap<String, Arc<Directory>>,
        allow_input: bool,
    ) -> Self {
        let checked = Instant::now();
        let grant = if device.as_ref().is_some_and(device::Device::trusted) {
            Grant::Standby
        } else {
            Grant::new(pin, checked)
        };
        Self {
            window: None,
            relayed: false,
            automatic: None,
            interrupted: Arc::new(AtomicBool::new(false)),
            grant,
            device,
            checked,
            machines,
            catalog: CatalogCursor::default(),
            allow_input,
            view: None,
            last_seq: 0,
        }
    }

    pub(in crate::phone) fn trusted(&self) -> bool {
        self.device.as_ref().is_some_and(device::Device::trusted)
    }

    fn disconnect(&mut self) {
        self.view = None;
        self.catalog = CatalogCursor::default();
        self.last_seq = 0;
        self.grant = if self.trusted() {
            Grant::Standby
        } else {
            Grant::Closed
        };
    }

    pub(in crate::phone) fn active(&mut self) -> RemoteResult<bool> {
        let now = Instant::now();
        if self.interrupted.swap(false, Ordering::AcqRel)
            && let Some(view) = &mut self.view
            && view.state == ViewState::Active
        {
            // A new connection can keep an unexpired login. A prior write
            // lease cannot survive, even when the target PTY is local.
            let was_live = view.frame.is_some();
            view.retire();
            if was_live {
                view.state = ViewState::Interrupted;
            }
        }
        if self.grant.expired(now) {
            self.disconnect();
        }
        if matches!(self.grant, Grant::Closed) {
            return Ok(false);
        }
        if let Some(service) = &mut self.automatic {
            let Some(device) = &self.device else {
                return Ok(false);
            };
            if !service.active(device, matches!(self.grant, Grant::Paired { .. }))? {
                return Ok(false);
            }
        }
        if let Some(window) = &mut self.window {
            let (paired, seconds, attempts) = self.grant.progress(now);
            if !window.poll(paired, seconds, attempts)? {
                self.grant = Grant::Closed;
                self.view = None;
                return Ok(false);
            }
        }
        if now.duration_since(self.checked) >= Duration::from_millis(500) {
            self.checked = now;
            if let Some(device) = &mut self.device
                && device.trusted()
                && !device.refresh()?
            {
                self.grant = Grant::Closed;
                self.view = None;
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(in crate::phone) fn handle(&mut self, request: Request) -> Reply {
        self.api(request, Instant::now())
            .unwrap_or_else(Reply::Status)
    }

    fn api(&mut self, request: Request, now: Instant) -> Result<Reply, u16> {
        if self.grant.expired(now) {
            return Err(401);
        }
        match request.path.as_str() {
            "/challenge" => {
                return match &mut self.device {
                    Some(device) => {
                        let mut challenge = device.challenge(now);
                        if self.automatic.is_some() {
                            challenge["qr_only"] = true.into();
                        }
                        json(challenge)
                    }
                    None => json(json!({"temporary":true})),
                };
            }
            "/pair" => {
                let token = match parse::<Pair>(&request.body)? {
                    Pair::Pin { pin } => {
                        if self.automatic.is_some() {
                            return Err(403);
                        }
                        let token = self.grant.pair(&pin, now)?.to_owned();
                        // A PIN never persists a browser or leaves the QR usable.
                        self.device = None;
                        token
                    }
                    Pair::Device(proof) => {
                        if let Some(service) = &mut self.automatic
                            && !service.current().unwrap_or(false)
                        {
                            self.grant = Grant::Closed;
                            return Err(401);
                        }
                        let device = self.device.as_mut().ok_or(401u16)?;
                        if let Some(service) = &mut self.automatic {
                            let verified = device
                                .verify_with(proof, now, |binding| service.prepare(binding))
                                .and_then(|ok| {
                                    if ok {
                                        service.approve(device)?;
                                    }
                                    Ok(ok)
                                });
                            match verified {
                                Ok(true) => {}
                                Ok(false) => return Err(401),
                                Err(_) => {
                                    self.grant = Grant::Closed;
                                    return Err(503);
                                }
                            }
                        } else if !device.verify(proof, now).map_err(|_| 503u16)? {
                            return Err(401);
                        }
                        self.grant.issue(now).to_owned()
                    }
                };
                self.view = None;
                self.catalog = CatalogCursor::default();
                self.last_seq = 0;
                eprintln!("JTerm • phone connected");
                return json(
                    json!({"token":token, "remembered":self.trusted(), "control":self.allow_input,
                        "lifetime": SESSION_LIMIT.as_secs(), "idle": IDLE.as_secs(),
                        "relayed": self.relayed, "automatic": self.automatic.is_some(),
                        "delta":true, "catalog":true, "history":true, "screen_bound":true,
                        "max_input":wire::MAX_INPUT_TEXT}),
                );
            }
            _ => (),
        }
        if !self.grant.authorize(request.bearer.as_deref(), now) {
            return Err(401);
        }
        match request.path.as_str() {
            "/disconnect" => {
                self.disconnect();
                eprintln!("JTerm • phone disconnected");
                Ok(Reply::Status(204))
            }
            "/list" => self.list(request.catalog),
            "/frame" => self.frame(parse(&request.body)?),
            "/history" => self.history(parse(&request.body)?),
            "/open" => self.open(parse(&request.body)?),
            "/input" => self.input(parse(&request.body)?, now),
            _ => Err(404),
        }
    }

    fn list(&mut self, known: Option<u32>) -> Result<Reply, u16> {
        // The stamp can reject a stale choice. It never grants access:
        // the owner and permissions are checked again at dispatch.
        let cursor = &mut self.catalog;
        if known == Some(cursor.revision)
            && cursor.revision != 0
            && cursor
                .stamps
                .iter()
                .copied()
                .eq(self.machines.values().map(|m| m.revision()))
        {
            return Ok(Reply::Status(204));
        }

        let mut machines = Vec::with_capacity(self.machines.len());
        let mut stamps = Vec::with_capacity(self.machines.len());
        for (id, machine) in &self.machines {
            // The revision must describe exactly the snapshot being sent.
            let (stamp, online, workspace) = machine.workspace();
            let mut panes = workspace.panes;
            stamps.push(stamp);
            if !self.allow_input {
                for pane in &mut panes {
                    pane.writable = false;
                }
            }
            let mut entry = Machine {
                id,
                online,
                panes,
                windows: vec![],
                tabs: vec![],
                chords: vec![],
            };
            if self.allow_input && known.is_some() && online {
                entry.windows.extend(workspace.windows);
                entry.tabs.extend(workspace.tabs);
                entry.chords.extend(workspace.chords);
            }
            machines.push(entry);
        }
        let revision = if known.is_some() {
            if cursor.revision == 0 || cursor.stamps != stamps {
                cursor.revision = cursor.revision.checked_add(1).ok_or(503u16)?;
                cursor.stamps = stamps;
            }
            Some(cursor.revision)
        } else {
            None
        };
        json(Catalog { revision, machines })
    }

    fn frame(&mut self, read: Read) -> Result<Reply, u16> {
        let Read {
            machine,
            pane,
            view,
            mut known,
            delta,
        } = read;
        let dir = self.machines.get(&machine).ok_or(404u16)?;
        if view == 0 || known.len() > 32 {
            return Err(400);
        }
        if let Some(current) = &self.view
            && (view < current.id
                || (view == current.id && (machine != current.machine || pane != current.pane)))
        {
            return Err(409);
        }
        if self.view.as_ref().is_none_or(|current| view > current.id) {
            self.view = Some(View {
                id: view,
                machine,
                pane: pane.clone(),
                state: ViewState::Active,
                owner: None,
                frame: None,
                history: HistoryWalk::default(),
            });
        }
        let current = self.view.as_mut().unwrap();
        let Some(owner) = dir.owner(&pane) else {
            current.retire();
            return json(wire::Reply::Gone);
        };
        if current.state != ViewState::Active {
            // After a transport interruption only, offer one immediate
            // full read on a *new* view if this registration still owns
            // the same PTY. Old clients can handle the usual gone status.
            let retry = current.state == ViewState::Interrupted && current.owner == Some(owner);
            current.retire();
            if retry {
                return json(json!({"status":"gone", "retry_view":true}));
            }
            return json(wire::Reply::Gone);
        }
        // A silent broker reconnect can occur between heartbeats. Require
        // a new phone view and local unlock even if the PTY survived it.
        // Busy and rejected writes invalidate the frame, not the owner binding.
        if *current.owner.get_or_insert(owner) != owner {
            current.retire();
            return json(wire::Reply::Gone);
        }
        // A canceled live poll can cross the first history page in transit.
        // It must neither erase issued continuations nor restore input. An
        // explicit full read or a new view can resume live output.
        if current.history.reviewing && !known.is_empty() {
            return json(wire::Reply::Busy);
        }
        if current
            .frame
            .as_ref()
            .is_none_or(|seen| seen.revision != known)
        {
            known.clear();
        }
        let full = known.is_empty();
        let mut reply = dir.bound(
            wire::Request::Read {
                pane,
                known,
                pages: true,
                codex: true,
            },
            Some(owner),
        );
        match &mut reply {
            wire::Reply::Frame { frame } => {
                frame.writable &= self.allow_input;
                if current.frame.is_none() {
                    // A fresh live frame after a historical read or an
                    // interrupted view starts a new walk, even if a client
                    // elects to reuse its existing numeric view.
                    current.history = HistoryWalk::default();
                }
                current.history.live(frame);
                let (rows, patch) = if delta {
                    let base = current
                        .frame
                        .as_ref()
                        .filter(|seen| !full && seen.generation == frame.generation);
                    index_rows(frame, base)?
                } else {
                    (RowIndex::new(), None)
                };
                current.frame = Some(Seen {
                    codex: frame.codex.as_deref().cloned(),
                    rows,
                    generation: frame.generation,
                    alternate: frame.alternate,
                    revision: frame.revision.clone(),
                    writable: frame.writable && self.allow_input,
                    updated: Instant::now(),
                });
                if let Some(patch) = patch {
                    return Ok(patch);
                }
            }
            wire::Reply::Unchanged if !full => {
                if let Some(seen) = &mut current.frame {
                    seen.updated = Instant::now();
                }
            }
            wire::Reply::Gone => current.retire(),
            _ => current.frame = None,
        }
        json(reply)
    }

    fn history(&mut self, read: History) -> Result<Reply, u16> {
        if read.view == 0 || read.generation == 0 || !wire::valid_cursor(&read.cursor) {
            return Err(400);
        }
        let current = self.view.as_mut().ok_or(409u16)?;
        if current.id != read.view || current.machine != read.machine || current.pane != read.pane {
            return Err(409);
        }
        let dir = self.machines.get(&read.machine).ok_or(404u16)?;
        let owner = current.owner.ok_or(409u16)?;
        if current.state != ViewState::Active || dir.owner(&read.pane) != Some(owner) {
            current.retire();
            return json(wire::Reply::Gone);
        }
        if current.history.generation != read.generation
            || !current.history.cursors.contains(&read.cursor)
        {
            return json(wire::Reply::Expired);
        }
        // Keep the view and owner, but not its write lease. A user reading
        // slowly can request another page without polling or renewing a live
        // frame. Returning to input always requires a fresh full live frame.
        current.frame = None;
        current.history.reviewing = true;
        let reply = dir.bound(
            wire::Request::History {
                pane: read.pane,
                generation: read.generation,
                cursor: read.cursor.clone(),
            },
            Some(owner),
        );
        match &reply {
            wire::Reply::History(page) => {
                if page.cursor == read.cursor {
                    return json(wire::Reply::Expired);
                }
                current.history.remember(&read.cursor);
                current.history.remember(&page.cursor);
            }
            wire::Reply::Gone => current.retire(),
            _ => {}
        }
        json(reply)
    }

    fn check_control(&mut self) -> Result<(), u16> {
        if !self.allow_input {
            return Err(403);
        }
        if let Some(service) = &mut self.automatic
            && !service.current().unwrap_or(false)
        {
            self.grant = Grant::Closed;
            return Err(401);
        }
        if let Some(device) = &mut self.device
            && !device.refresh().unwrap_or(false)
        {
            self.grant = Grant::Closed;
            return Err(401);
        }
        Ok(())
    }

    fn open(&mut self, open: Open) -> Result<Reply, u16> {
        if let wire::OpenTarget::Tab { pane } = &open.target
            && !wire::valid_pane(pane)
        {
            return Err(400);
        }
        self.check_control()?;
        if open.seq <= self.last_seq || open.revision == 0 || open.revision != self.catalog.revision
        {
            return Err(409);
        }
        let (index, (_, dir)) = self
            .machines
            .iter()
            .enumerate()
            .find(|(_, (id, _))| **id == open.machine)
            .ok_or(404u16)?;
        let stamp = *self.catalog.stamps.get(index).ok_or(409u16)?;
        // Do not share a write receipt or a frame grant with the new PTY.
        // Consume before dispatch even when the response may be lost.
        self.last_seq = open.seq;
        if let Some(view) = &mut self.view {
            view.frame = None;
        }
        json(dir.open(open.target, open.start, Some(stamp)))
    }

    fn input(&mut self, write: Write, now: Instant) -> Result<Reply, u16> {
        self.check_control()?;
        if !write.input.valid() {
            return Err(400);
        }
        if write.seq <= self.last_seq {
            return Err(409);
        }
        // Consume before dispatch. A timed-out acknowledgement is ambiguous.
        self.last_seq = write.seq;
        let current = self.view.as_mut().ok_or(409u16)?;
        let seen = current.frame.as_ref().ok_or(409u16)?;
        if current.id != write.view
            || current.machine != write.machine
            || current.pane != write.pane
            || seen.generation != write.generation
            || (matches!(&write.input, wire::Input::Chord { .. }) && write.alternate.is_none())
            || write.alternate.is_some_and(|shown| shown != seen.alternate)
            || now.saturating_duration_since(seen.updated) > VIEW_LEASE
        {
            return Err(409);
        }
        if !seen.writable {
            return Err(403);
        }
        if let wire::Input::Codex { action } = &write.input
            && (write.alternate != Some(seen.alternate)
                || !seen.codex.as_ref().is_some_and(|cx| cx.permits(action)))
        {
            return Err(409);
        }
        let dir = self.machines.get(&write.machine).ok_or(404u16)?;
        let reply = dir.bound(
            wire::Request::Write {
                pane: write.pane,
                generation: write.generation,
                input: write.input,
            },
            Some(current.owner.ok_or(409u16)?),
        );
        if matches!(reply, wire::Reply::Gone) {
            current.retire();
        } else if !matches!(reply, wire::Reply::Accepted) {
            current.frame = None;
        }
        json(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_reads_do_not_opt_in_to_delta() {
        let read: Read = parse(br#"{"machine":"m","pane":"p","view":1}"#).unwrap();
        assert!(!read.delta);
        assert!(parse::<Read>(br#"{"machine":"m","pane":"p","view":1,"delta":1}"#).is_err());
    }

    #[test]
    fn history_retains_visible_and_in_flight_cursors_then_bounded_pages() {
        let mut frame = wire::Frame {
            rows: vec![vec![]],
            cols: 40,
            history: 0,
            alternate: false,
            generation: 7,
            writable: false,
            revision: "a".repeat(16),
            clipped: false,
            history_cursor: String::new(),
            codex: None,
        };
        let mut walk = HistoryWalk::default();
        for id in ["one", "two", "three", "three"] {
            frame.history_cursor = id.into();
            walk.live(&frame);
        }
        assert_eq!(walk.cursors, ["two", "three"]);
        for n in 0..1100 {
            walk.remember(&format!("row{n}"));
        }
        assert_eq!(walk.cursors.len(), 1024);
        assert_eq!(walk.cursors.front().unwrap(), "row76");
        walk.remember("row76");
        assert_eq!(walk.cursors.len(), 1024);
        assert_eq!(walk.cursors.back().unwrap(), "row76");
        frame.generation += 1;
        walk.live(&frame);
        assert_eq!(walk.cursors, ["three"]);
        frame.history_cursor.clear();
        frame.alternate = true;
        walk.live(&frame);
        assert!(walk.cursors.is_empty());
    }

    #[test]
    fn delta_round_trip_preserves_scrolling_styles_and_metadata() {
        let mut frame = wire::Frame {
            rows: (0..72)
                .map(|n| vec![wire::Run(format!("{n} {}", "终端".repeat(20)), 1, -1, 0)])
                .collect(),
            cols: 100,
            history: 48,
            alternate: false,
            generation: 10,
            writable: true,
            revision: "1234567890abcdef".into(),
            clipped: false,
            history_cursor: "h1234567890abcdef0".into(),
            codex: None,
        };
        let (rows, patch) = index_rows(&frame, None).unwrap();
        assert!(patch.is_none());
        let original = json!(frame.rows);
        let seen = Seen {
            codex: None,
            rows,
            generation: frame.generation,
            alternate: frame.alternate,
            revision: frame.revision.clone(),
            writable: true,
            updated: Instant::now(),
        };
        // The foreground program can change without changes to the rows.
        // Changes to prompt availability must survive a rows-only delta.
        frame.codex = Some(Box::new(wire::CodexView {
            mouse: false,
            prompt: true,
            latest: false,
            toggles: vec![],
        }));
        frame.revision = "0123456789abcdef".into();
        let (_, Some(Reply::Json(payload))) = index_rows(&frame, Some(&seen)).unwrap() else {
            panic!("expected metadata delta");
        };
        let packet: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(packet["frame"]["codex"]["prompt"], true);
        assert!(
            packet["frame"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row.is_number())
        );
        frame.codex = None;
        frame.rows.remove(0);
        frame.rows[1][0].3 = 16;
        frame.rows.push(vec![]);
        frame.revision = "abcdef1234567890".into();
        frame.history_cursor = "h1234567890abcdf00".into();
        frame.writable = false;
        frame.clipped = true;
        let (_, Some(Reply::Json(payload))) = index_rows(&frame, Some(&seen)).unwrap() else {
            panic!("expected row references");
        };
        let mut packet: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(packet["status"], "delta");
        assert_eq!(packet["base"], seen.revision);
        let rows = packet["frame"]["rows"].as_array_mut().unwrap();
        assert_eq!(rows[0], 1);
        assert!(rows[1].is_array());
        for row in rows {
            if let Some(index) = row.as_u64() {
                *row = original[index as usize].clone();
            }
        }
        assert_eq!(packet["frame"], json!(frame));
        let full = serde_json::to_vec(&wire::Reply::Frame { frame }).unwrap();
        assert!(payload.len() * 10 < full.len());
    }
}
