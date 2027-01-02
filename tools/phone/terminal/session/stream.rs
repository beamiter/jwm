//! Optional incremental replies for persistent session readers. A poll is
//! synchronous, so the reader can acknowledge its own last complete view.
use super::{Client, Focus, Proposal, RemoteResult, Request, Response, Role, State, wire};
use std::cmp::Ordering;

const LOCAL: &str = "jterm-sync-v1:";
const GUEST: &str = "invite-sync-v1:";
// A v2 probe still uses an ordinary, side-effect-free Poll. Only a
// matching Update proves both the invitation host and broker support a
// combined input receipt. A cache miss is retried as v1 on the next poll.
const LOCAL_SYNC: &str = "jterm-sync-v2:";
const GUEST_SYNC: &str = "invite-sync-v2:";
// Only v3 peers may receive writer metadata. Older brokers treat the
// marker as a cache miss, then independently negotiate v2/v1 as before.
const LOCAL_PRESENCE: &str = "jterm-sync-v3:";
const GUEST_PRESENCE: &str = "invite-sync-v3:";
const FRESH: u8 = u8::MAX;
const _: () = assert!(wire::MAX_ROWS <= FRESH as usize);

pub(super) fn valid_revision(rev: &str) -> bool {
    rev.len() == 16 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn revision<'a>(known: &'a str, prefix: &str) -> Option<&'a str> {
    known.strip_prefix(prefix).filter(|rev| valid_revision(rev))
}

pub(super) fn local_base(known: &str) -> Option<&str> {
    revision(known, LOCAL)
        .or_else(|| revision(known, LOCAL_SYNC))
        .or_else(|| revision(known, LOCAL_PRESENCE))
}

pub(super) fn sync_probe(known: &str) -> bool {
    revision(known, LOCAL_SYNC).is_some()
}

pub(super) fn presence_probe(known: &str) -> bool {
    revision(known, LOCAL_PRESENCE).is_some()
}

pub(super) fn negotiated(known: &str, client: &Client) -> bool {
    match client {
        Client::Local(_) => local_base(known).is_some(),
        Client::Guest(_) => revision(known, GUEST)
            .or_else(|| revision(known, GUEST_SYNC))
            .or_else(|| revision(known, GUEST_PRESENCE))
            .is_some(),
    }
}

// An older host passes the guest marker through verbatim. Even a new broker
// then returns an ordinary State, which the older host knows how to decode.
pub(super) fn forwarded(known: String) -> String {
    if let Some(rev) = revision(&known, GUEST_PRESENCE) {
        return format!("{LOCAL_PRESENCE}{rev}");
    }
    if let Some(rev) = revision(&known, GUEST_SYNC) {
        return format!("{LOCAL_SYNC}{rev}");
    }
    match revision(&known, GUEST) {
        Some(rev) => format!("{LOCAL}{rev}"),
        None => known,
    }
}

// One sorted list per distinct acknowledged screen, shared across readers.
// Never retain previous grid text in the broker. Stable tie breaking on the
// position pairs duplicates one-to-one, including when a log scrolls.
pub(super) struct Index {
    revision: String,
    cols: usize,
    alternate: bool,
    rows: Vec<([u8; 32], u8, usize)>,
}

impl Index {
    pub(super) fn matches(&self, revision: &str) -> bool {
        self.revision == revision
    }

    pub(super) fn new(frame: &wire::Frame) -> Self {
        let mut scratch = Vec::new();
        let mut rows = Vec::with_capacity(frame.rows.len());
        for (i, row) in frame.rows.iter().enumerate() {
            if !row.is_empty() {
                let key = super::super::gateway::row_digest(row, &mut scratch);
                rows.push((key, i as u8, scratch.len()));
            }
        }
        rows.sort_unstable();
        Self {
            revision: frame.revision.clone(),
            cols: frame.cols,
            alternate: frame.alternate,
            rows,
        }
    }

    pub(super) fn encode(
        &self,
        frame: &wire::Frame,
        base: &str,
        previous: Option<&Self>,
    ) -> (wire::Frame, Vec<u8>) {
        let Some(old) = previous.filter(|old| {
            old.revision == base && old.cols == self.cols && old.alternate == self.alternate
        }) else {
            return (frame.clone(), vec![]);
        };
        let mut slots = vec![FRESH; frame.rows.len()];
        let mut before = old.rows.iter().peekable();
        let mut after = self.rows.iter().peekable();
        let mut saved = 0;
        while let (Some((a, src, _)), Some((b, dst, bytes))) = (before.peek(), after.peek()) {
            match a.cmp(b) {
                Ordering::Less => {
                    before.next();
                }
                Ordering::Greater => {
                    after.next();
                }
                Ordering::Equal => {
                    slots[*dst as usize] = *src;
                    saved += *bytes;
                    before.next();
                    after.next();
                }
            }
        }
        // References for very sparse screens can cost more than a full row.
        if saved <= slots.len() * 4 + 16 {
            return (frame.clone(), vec![]);
        }
        let rows = frame
            .rows
            .iter()
            .zip(&slots)
            .filter(|(_, s)| **s == FRESH)
            .map(|(row, _)| row.clone())
            .collect();
        (
            wire::Frame {
                rows,
                cols: frame.cols,
                history: frame.history,
                alternate: frame.alternate,
                generation: frame.generation,
                writable: frame.writable,
                revision: frame.revision.clone(),
                clipped: frame.clipped,
                history_cursor: frame.history_cursor.clone(),
                codex: frame.codex.clone(),
            },
            slots,
        )
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    pub id: String,
    pub base: String,
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<super::Presence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<Focus>,
    pub turn: u64,
    // Absence reuses the board. An empty array explicitly clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposals: Option<Vec<Proposal>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<wire::Frame>,
    // Empty for a complete frame. Otherwise one position per output row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<u8>,
}

impl Update {
    fn restore(
        mut self,
        state: &mut State,
        spare_rows: &mut Vec<Vec<wire::Run>>,
    ) -> RemoteResult<(State, Mapping)> {
        let old = state.frame.as_mut().ok_or("missing session frame")?;
        if self.id != state.id || self.base != old.revision || self.turn < state.turn {
            return Err("session update does not match the previous snapshot".into());
        }
        if let Some(frame) = &self.frame
            && (frame.generation != old.generation || (frame.writable && state.role != Role::Edit))
        {
            return Err("invalid session target or grant".into());
        }
        if let Some(p) = &self.presence
            && (state
                .presence
                .as_ref()
                .is_some_and(|old| old.member != p.member)
                || (self.frame.as_ref().unwrap_or(old).writable
                    && (p.paused || p.writer.as_ref().is_some_and(|w| w.member != p.member))))
        {
            return Err("inconsistent session input grant".into());
        }
        if !self.slots.is_empty() {
            let frame = self.frame.as_mut().ok_or("missing session update rows")?;
            if self.slots.len() > wire::MAX_ROWS
                || frame.cols != old.cols
                || frame.alternate != old.alternate
            {
                return Err("invalid grid transition".into());
            }
            // Fill the previous poll's empty buffer. Reserve only after
            // bounding slots, including on the first update or after growth.
            let mut used = [false; wire::MAX_ROWS];
            let mut fresh =
                std::mem::replace(&mut frame.rows, std::mem::take(spare_rows)).into_iter();
            frame.rows.reserve(self.slots.len());
            for &slot in &self.slots {
                let row = if slot == FRESH {
                    fresh.next().ok_or("missing session row")?
                } else {
                    let i = slot as usize;
                    if i >= old.rows.len() || std::mem::replace(&mut used[i], true) {
                        return Err("invalid session row reference".into());
                    }
                    std::mem::take(&mut old.rows[i])
                };
                frame.rows.push(row);
            }
            if fresh.next().is_some() {
                return Err("extra session rows".into());
            }
            // Retain only the outer allocation. Drop every unused row now.
            old.rows.clear();
            *spare_rows = std::mem::take(&mut old.rows);
        }
        // Both readers compare old and new metadata before repainting or
        // emitting JSON. Once another change guarantees an update, move
        // unchanged proposals instead of copying up to 32 KiB of text.
        let changed = self.frame.is_some()
            || self.turn != state.turn
            || self.focus != state.focus
            || self.members != state.members;
        let update = State {
            id: self.id,
            role: state.role,
            title: state.title.clone(),
            members: self.members,
            presence: self.presence,
            focus: self.focus,
            turn: self.turn,
            proposals: self.proposals.unwrap_or_else(|| {
                if changed {
                    std::mem::take(&mut state.proposals)
                } else {
                    state.proposals.clone()
                }
            }),
            frame: self.frame,
        };
        if !update.valid() {
            return Err("invalid reconstructed session state".into());
        }
        Ok((
            update,
            Mapping {
                base: self.base,
                slots: self.slots,
            },
        ))
    }
}

/// Validated by restore. The mirror can reuse already formatted display
/// rows when the last painted frame really is the base of this update.
pub(super) struct Mapping {
    base: String,
    slots: Vec<u8>,
}

impl Mapping {
    pub(super) fn previous_row(&self, revision: &str, row: usize) -> Option<usize> {
        let slot = *self.slots.get(row)?;
        (self.base == revision && slot != FRESH).then_some(slot as usize)
    }
}

#[derive(Default, PartialEq, Eq)]
enum Protocol {
    #[default]
    Probe,
    PresenceProbe,
    Presence,
    Combined,
    Incremental,
    Full,
}

#[derive(Default)]
pub(super) struct Poller {
    protocol: Protocol,
    pending: Option<(State, Mapping)>,
    spare_rows: Vec<Vec<wire::Run>>,
    pub mapping: Option<Mapping>,
}

impl Poller {
    pub(super) fn with_presence() -> Self {
        Self {
            protocol: Protocol::PresenceProbe,
            ..Self::default()
        }
    }

    // The viewer and the agent always call poll immediately after an
    // action. Feed a combined receipt through the same reconstruction,
    // validation and input barriers as a separate poll.
    pub(super) fn act(
        &mut self,
        client: &mut Client,
        state: &mut State,
        action: Request,
    ) -> RemoteResult<Response> {
        if self.pending.is_some() {
            return Err("unconsumed session update".into());
        }
        let Request::Write {
            input,
            turn,
            generation,
            alternate,
        } = action
        else {
            return client.exchange(action);
        };
        if !matches!(self.protocol, Protocol::Combined | Protocol::Presence) {
            return client.exchange(Request::Write {
                input,
                turn,
                generation,
                alternate,
            });
        }
        let base = &state
            .frame
            .as_ref()
            .ok_or("missing session frame")?
            .revision;
        match client.exchange(Request::WriteSync {
            base: base.clone(),
            input,
            turn,
            generation,
            alternate,
        })? {
            Response::Update(update) => {
                if update.turn <= turn
                    || (self.protocol == Protocol::Presence && update.presence.is_none())
                {
                    return Err("input receipt does not match the live pane".into());
                }
                // Do not acknowledge a malformed delta. The agent must stop
                // its queue and the viewer must keep its draft on uncertainty.
                self.pending = Some(update.restore(state, &mut self.spare_rows)?);
                Ok(Response::Ok)
            }
            other => Ok(other),
        }
    }

    pub(super) fn poll(
        &mut self,
        client: &mut Client,
        state: &mut State,
    ) -> RemoteResult<Response> {
        let rev = &state
            .frame
            .as_ref()
            .ok_or("missing session frame")?
            .revision;
        let probe = state.role == Role::Edit && self.protocol == Protocol::Probe;
        let presence = matches!(self.protocol, Protocol::PresenceProbe | Protocol::Presence);
        self.mapping = None;
        if let Some((next, mapping)) = self.pending.take() {
            self.mapping = Some(mapping);
            return Ok(Response::State(next));
        }
        let prefix = match client {
            _ if self.protocol == Protocol::Full => "",
            Client::Local(_) if presence => LOCAL_PRESENCE,
            Client::Guest(_) if presence => GUEST_PRESENCE,
            Client::Local(_) if probe => LOCAL_SYNC,
            Client::Guest(_) if probe => GUEST_SYNC,
            Client::Local(_) => LOCAL,
            Client::Guest(_) => GUEST,
        };
        let known = format!("{prefix}{rev}");
        let reply = client.exchange(Request::Poll { known })?;
        if self.protocol == Protocol::Probe && !matches!(reply, Response::Busy) {
            self.protocol = Protocol::Incremental;
        }
        match reply {
            Response::Update(update) if self.protocol != Protocol::Full => {
                if presence != update.presence.is_some() {
                    return Err("unexpected session presence response".into());
                }
                let (next, mapping) = update.restore(state, &mut self.spare_rows)?;
                if presence {
                    self.protocol = Protocol::Presence;
                } else if probe {
                    self.protocol = Protocol::Combined;
                }
                self.mapping = Some(mapping);
                Ok(Response::State(next))
            }
            // A legacy broker treats the marker as a cache miss. Don't pay
            // for a full screen on every idle poll for this connection.
            Response::State(mut next) => {
                // A capability probe alone must not emit a duplicate watch
                // event or hide a permission change on a static screen.
                if self.protocol != Protocol::Full
                    && let (Some(a), Some(b)) = (&state.frame, &next.frame)
                    && a.revision == b.revision
                    && a.generation == b.generation
                    && a.alternate == b.alternate
                    && a.writable == b.writable
                {
                    next.frame = None;
                }
                if self.protocol == Protocol::PresenceProbe {
                    self.protocol = Protocol::Probe;
                } else if self.protocol == Protocol::Presence {
                    return Err("session presence was lost".into());
                } else if !probe {
                    self.protocol = Protocol::Full;
                }
                Ok(Response::State(next))
            }
            other => Ok(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use wire::Run;

    fn state() -> State {
        let row = |s: &str| vec![Run(s.to_owned(), 0x1123456, -1, 1)];
        State {
            id: "c".repeat(32),
            title: "借用画面".into(),
            role: Role::View,
            turn: 8,
            members: vec!["Ember".into()],
            presence: None,
            focus: None,
            proposals: vec![Proposal {
                id: 2,
                turn: 7,
                text: "方案".into(),
                author: "Ember".into(),
            }],
            frame: Some(wire::Frame {
                rows: vec![
                    row("终端"),
                    row("same"),
                    row("same"),
                    row("cursor"),
                    row("styled"),
                ],
                cols: 80,
                history: 1,
                generation: 1,
                alternate: false,
                writable: false,
                revision: "a".repeat(16),
                clipped: false,
                history_cursor: "older".into(),
                codex: None,
            }),
        }
    }

    fn patch(state: &State, mut frame: wire::Frame) -> Update {
        let old = state.frame.as_ref().unwrap();
        frame.revision = "b".repeat(16);
        let (frame, slots) =
            Index::new(&frame).encode(&frame, &old.revision, Some(&Index::new(old)));
        Update {
            id: state.id.clone(),
            base: old.revision.clone(),
            turn: state.turn,
            members: state.members.clone(),
            presence: None,
            focus: None,
            frame: Some(frame),
            proposals: None,
            slots,
        }
    }

    #[test]
    fn scrolling_moves_duplicates_once_and_keeps_style_cursor_and_proposals() {
        let mut state = state();
        let mut frame = state.frame.clone().unwrap();
        frame.rows.rotate_left(1);
        frame.rows[2][0].3 |= 16;
        frame.rows[3][0].1 = 42;
        frame.history_cursor = "oldest".into();
        let update = patch(&state, frame.clone());
        assert_eq!(update.slots, [1, 2, FRESH, FRESH, 0]);
        assert_eq!(update.frame.as_ref().unwrap().rows.len(), 2);
        let data = serde_json::to_vec(&Response::Update(update)).unwrap();
        let Response::Update(update) = serde_json::from_slice(&data).unwrap() else {
            panic!()
        };
        let (next, mapping) = update.restore(&mut state, &mut Vec::new()).unwrap();
        frame.revision = "b".repeat(16);
        assert_eq!(
            serde_json::to_value(next.frame.unwrap()).unwrap(),
            serde_json::to_value(frame).unwrap()
        );
        assert_eq!(next.proposals[0].text, "方案");
        assert_eq!(mapping.previous_row(&"a".repeat(16), 0), Some(1));
        assert_eq!(mapping.previous_row(&"a".repeat(16), 2), None);
        assert_eq!(mapping.previous_row(&"b".repeat(16), 0), None);
    }

    #[test]
    fn scrolling_alternates_empty_buffers_and_preserves_every_row() {
        let mut current = state();
        let row = |i| vec![Run(format!("编译第{i}项"), 7, -1, 0)];
        current.frame.as_mut().unwrap().rows = (0..96).map(row).collect();
        let mut spare = Vec::new();
        for n in 96..128 {
            let frame = current.frame.as_ref().unwrap();
            let old_buffer = frame.rows.as_ptr();
            let next_buffer = spare.as_ptr();
            let mut expected = frame.clone();
            expected.rows.remove(0);
            expected.rows.push(row(n));
            let mut update = patch(&current, expected.clone());
            assert_eq!(update.frame.as_ref().unwrap().rows.len(), 1);
            update.frame.as_mut().unwrap().revision = format!("{n:016x}");
            expected.revision = format!("{n:016x}");
            let (next, _) = update.restore(&mut current, &mut spare).unwrap();
            assert!(spare.is_empty());
            assert_eq!(spare.as_ptr(), old_buffer);
            let restored = next.frame.as_ref().unwrap();
            if n > 96 {
                assert_eq!(restored.rows.as_ptr(), next_buffer);
            }
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            current = next;
        }
    }

    #[test]
    fn metadata_moves_drafts_only_when_the_reader_already_has_a_change() {
        let mut current = state();
        let mut update = patch(&current, current.frame.clone().unwrap());
        update.frame = None;
        update.slots.clear();
        update.members.push("Forge".into());
        let text = current.proposals[0].text.as_ptr();
        let (next, _) = update.restore(&mut current, &mut Vec::new()).unwrap();
        assert_eq!(next.proposals[0].text.as_ptr(), text);
        assert!(next.frame.is_none());

        // An identical metadata-only reply must not manufacture a change.
        let mut current = state();
        let mut update = patch(&current, current.frame.clone().unwrap());
        update.frame = None;
        update.slots.clear();
        let (next, _) = update.restore(&mut current, &mut Vec::new()).unwrap();
        assert!(next.proposals == current.proposals);
        assert_eq!(next.proposals[0].text, "方案");
    }

    #[test]
    fn layout_changes_and_unknown_baselines_send_all_rows() {
        let state = state();
        let old = state.frame.as_ref().unwrap();
        let index = Index::new(old);
        {
            let mut frame = old.clone();
            frame.cols += 1;
            assert!(patch(&state, frame.clone()).slots.is_empty());
            frame.cols = old.cols;
            frame.alternate = true;
            frame.history = 0;
            frame.history_cursor.clear();
            assert!(patch(&state, frame).slots.is_empty());
        }
        assert!(index.encode(old, "another", Some(&index)).1.is_empty());
        assert!(index.encode(old, &old.revision, None).1.is_empty());
    }

    #[test]
    fn a_static_grid_can_change_input_grants_or_clear_the_board() {
        let mut state = state();
        state.role = Role::Edit;
        let mut frame = state.frame.clone().unwrap();
        frame.writable = true;
        let mut update = patch(&state, frame);
        let next = update.frame.as_mut().unwrap();
        next.revision.clone_from(&update.base);
        assert!(next.rows.is_empty());
        let (mut state, _) = update.restore(&mut state, &mut Vec::new()).unwrap();
        assert!(state.frame.as_ref().unwrap().writable);
        let mut update = patch(&state, state.frame.clone().unwrap());
        update.frame = None;
        update.slots.clear();
        update.proposals = Some(vec![]);
        let (next, _) = update.restore(&mut state, &mut Vec::new()).unwrap();
        assert!(next.proposals.is_empty() && next.frame.is_none());
        assert_eq!(state.proposals.len(), 1);
    }

    #[test]
    fn invalid_references_targets_permissions_and_reconstructed_frames_fail_closed() {
        let reject = |change: fn(&mut Update)| {
            let mut state = state();
            let mut update = patch(&state, state.frame.clone().unwrap());
            change(&mut update);
            assert!(update.restore(&mut state, &mut Vec::new()).is_err());
        };
        reject(|p| p.slots[2] = 1);
        reject(|p| p.slots[2] = 200);
        reject(|p| p.slots[2] = FRESH);
        reject(|p| p.slots.resize(wire::MAX_ROWS + 1, 0));
        reject(|p| p.frame.as_mut().unwrap().rows.push(vec![]));
        reject(|p| p.frame = None);
        reject(|p| p.frame.as_mut().unwrap().cols += 1);
        reject(|p| p.frame.as_mut().unwrap().generation += 1);
        reject(|p| p.frame.as_mut().unwrap().alternate = true);
        reject(|p| p.frame.as_mut().unwrap().writable = true);
        reject(|p| p.frame.as_mut().unwrap().history = 7);
        reject(|p| p.members.push("\x1b[2J".into()));
        reject(|p| p.turn -= 1);
        reject(|p| p.id = "d".repeat(32));
        reject(|p| p.base = "f".repeat(16));
    }

    #[test]
    fn only_a_stream_aware_invitation_host_translates_the_guest_marker() {
        let rev = "0123456789abcdef";
        let guest = format!("{GUEST}{rev}");
        assert_eq!(local_base(&guest), None);
        assert_eq!(local_base(&forwarded(guest)), Some(rev));
        for known in [
            rev,
            "",
            "jterm-sync-v1:x",
            "jterm-sync-v1:0123456789abcdef0",
            "invite-sync-v1:bad",
        ] {
            assert_eq!(forwarded(known.to_owned()), known);
            assert_eq!(local_base(known), None);
        }
    }

    #[test]
    fn v3_miss_falls_back_to_combined_receipts_on_a_v2_broker() {
        let mut current = state();
        current.role = Role::Edit;
        let (reader, mut broker) = UnixStream::pair().unwrap();
        let mut client = Client::Local(reader);
        let mut poller = Poller::with_presence();
        let rev = current.frame.as_ref().unwrap().revision.clone();
        let guest = format!("{GUEST_PRESENCE}{rev}");
        assert!(!presence_probe(&guest));
        assert!(presence_probe(&forwarded(guest)));
        let v2 = patch(&current, current.frame.clone().unwrap());
        for (prefix, reply) in [
            (LOCAL_PRESENCE, Response::Busy),
            (LOCAL_PRESENCE, Response::State(current.clone())),
            (LOCAL_SYNC, Response::Update(v2)),
        ] {
            wire::send(&mut broker, &reply, wire::MAX_REPLY).unwrap();
            let response = poller.poll(&mut client, &mut current).unwrap();
            if prefix == LOCAL_PRESENCE {
                assert!(matches!(
                    response,
                    Response::Busy | Response::State(State { frame: None, .. })
                ));
            }
            let Request::Poll { known } = wire::receive(&mut broker, wire::MAX_REQUEST).unwrap()
            else {
                panic!()
            };
            assert_eq!(known, format!("{prefix}{rev}"));
        }
        assert!(poller.protocol == Protocol::Combined);
    }

    #[test]
    fn writer_updates_cannot_change_seats_or_reuse_a_revoked_input_grant() {
        use super::super::{Presence, Writer};
        let mut current = state();
        current.role = Role::Edit;
        current.frame.as_mut().unwrap().writable = true;
        current.presence = Some(Presence {
            member: 2,
            paused: false,
            writer: None,
        });
        let mut update = patch(&current, current.frame.clone().unwrap());
        update.frame = None;
        update.slots.clear();
        update.presence = Some(Presence {
            member: 2,
            paused: false,
            writer: Some(Writer {
                member: 1,
                name: "Ember".into(),
            }),
        });
        assert!(update.restore(&mut current, &mut vec![]).is_err());
        let mut update = patch(&current, current.frame.clone().unwrap());
        update.presence = Some(Presence {
            member: 1,
            paused: false,
            writer: None,
        });
        assert!(update.restore(&mut current, &mut vec![]).is_err());
    }

    #[test]
    fn v2_is_opt_in_and_receipt_replaces_exactly_one_poll() {
        let mut current = state();
        current.role = Role::Edit;
        current.frame.as_mut().unwrap().writable = true;
        let (reader, mut broker) = UnixStream::pair().unwrap();
        let mut client = Client::Local(reader);
        let mut poller = Poller::default();
        let write = || Request::Write {
            input: wire::Input::Key {
                key: wire::Key::Enter,
            },
            turn: 8,
            generation: 1,
            alternate: false,
        };
        let request =
            |socket: &mut UnixStream| wire::receive::<Request>(socket, wire::MAX_REQUEST).unwrap();
        let reply = |socket: &mut UnixStream, message: Response| {
            wire::send(socket, &message, wire::MAX_REPLY).unwrap()
        };
        // No speculative upgrade on the first input.
        reply(&mut broker, Response::error("refused"));
        assert!(matches!(
            poller.act(&mut client, &mut current, write()).unwrap(),
            Response::Error { .. }
        ));
        assert!(matches!(request(&mut broker), Request::Write { .. }));
        let probe = patch(&current, current.frame.clone().unwrap());
        reply(&mut broker, Response::Update(probe));
        let Response::State(mut next) = poller.poll(&mut client, &mut current).unwrap() else {
            panic!()
        };
        assert!(matches!(request(&mut broker), Request::Poll { known } if sync_probe(&known)));
        let mut echo = patch(&next, next.frame.clone().unwrap());
        echo.turn = 9;
        reply(&mut broker, Response::Update(echo));
        assert!(matches!(
            poller.act(&mut client, &mut next, write()).unwrap(),
            Response::Ok
        ));
        assert!(matches!(
            request(&mut broker),
            Request::WriteSync { turn: 8, .. }
        ));
        assert!(poller.act(&mut client, &mut next, write()).is_err());
        let Response::State(mut changed) = poller.poll(&mut client, &mut next).unwrap() else {
            panic!()
        };
        assert_eq!(changed.turn, 9);
        assert!(changed.frame.is_some());
        // A subsequent read is an independent v1 poll. The receipt cannot
        // ever authorize a second action or stand in for another poll.
        reply(&mut broker, Response::Unchanged);
        assert!(matches!(
            poller.poll(&mut client, &mut changed).unwrap(),
            Response::Unchanged
        ));
        assert!(
            matches!(request(&mut broker), Request::Poll { known } if known.starts_with(LOCAL))
        );
        broker.set_nonblocking(true).unwrap();
        assert_eq!(
            std::io::Read::read(&mut broker, &mut [0])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn malformed_combined_reply_never_acknowledges_input() {
        let mut current = state();
        current.role = Role::Edit;
        current.frame.as_mut().unwrap().writable = true;
        let mut invalid = patch(&current, current.frame.clone().unwrap());
        invalid.turn += 1;
        invalid.frame = None;
        invalid.slots = vec![0];
        let (reader, mut broker) = UnixStream::pair().unwrap();
        wire::send(&mut broker, &Response::Update(invalid), wire::MAX_REPLY).unwrap();
        let mut poller = Poller {
            protocol: Protocol::Combined,
            ..Poller::default()
        };
        let write = Request::Write {
            input: wire::Input::Key {
                key: wire::Key::Enter,
            },
            turn: current.turn,
            generation: 1,
            alternate: false,
        };
        assert!(
            poller
                .act(&mut Client::Local(reader), &mut current, write)
                .is_err()
        );
        assert!(poller.pending.is_none());
    }

    #[test]
    fn v2_miss_preserves_incremental_delivery_on_a_v1_broker() {
        let mut current = state();
        current.role = Role::Edit;
        let (reader, mut broker) = UnixStream::pair().unwrap();
        let mut client = Client::Local(reader);
        let mut poller = Poller::default();
        let revision = current.frame.as_ref().unwrap().revision.clone();
        let guest = format!("{GUEST_SYNC}{revision}");
        assert!(!sync_probe(&guest));
        assert!(sync_probe(&forwarded(guest)));
        for (prefix, reply) in [
            (LOCAL_SYNC, Response::Busy),
            (LOCAL_SYNC, Response::State(current.clone())),
            (LOCAL, Response::Unchanged),
        ] {
            wire::send(&mut broker, &reply, wire::MAX_REPLY).unwrap();
            let _ = poller.poll(&mut client, &mut current).unwrap();
            let Request::Poll { known } = wire::receive(&mut broker, wire::MAX_REQUEST).unwrap()
            else {
                panic!()
            };
            assert_eq!(known, format!("{prefix}{revision}"));
        }
        assert!(poller.protocol == Protocol::Incremental);
    }

    #[test]
    fn old_broker_cache_miss_downgrades_once_per_connection() {
        let mut current = state();
        let rev = current.frame.as_ref().unwrap().revision.clone();
        let (reader, mut broker) = UnixStream::pair().unwrap();
        let mut client = Client::Local(reader);
        let mut poller = Poller::default();
        for (reply, expected) in [
            (Response::State(state()), format!("{LOCAL}{rev}")),
            (Response::Unchanged, rev),
        ] {
            wire::send(&mut broker, &reply, wire::MAX_REPLY).unwrap();
            let reply = poller.poll(&mut client, &mut current).unwrap();
            assert!(matches!(
                reply,
                Response::State(State { frame: None, .. }) | Response::Unchanged
            ));
            let Request::Poll { known } = wire::receive(&mut broker, wire::MAX_REQUEST).unwrap()
            else {
                panic!()
            };
            assert_eq!(known, expected);
        }
    }
}
