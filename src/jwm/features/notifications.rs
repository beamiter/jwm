//! Backend-neutral notification history.
//!
//! JWM renders notifications itself (see `compositor_common::toast`), so it
//! also has to remember them: a toast that faded out while the user was in a
//! fullscreen app, or one that Do-Not-Disturb suppressed, must still be
//! reachable afterwards. This module owns that history — identifier
//! allocation, replacement, bounded eviction, and the pure row/age formatting
//! the notification-center panel renders — so the freedesktop bridge, the IPC
//! surface, and the panel all agree on one representation.
//!
//! The history survives a restart (see [`HISTORY_FILE`]): loading and saving
//! are a thin file-IO shell around the pure [`serialize_history`] /
//! [`parse_history`] pair, with the writes themselves on a thread of their
//! own (see `HistoryWriter`) so the compositor never waits on an fsync.
//! Everything else here is pure: no backend, no clock of its own (callers
//! pass the timestamp), so it is exercised directly by unit tests.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

mod search;
pub(super) use search::NotificationSearch;

use super::gif_recording::{GifNotificationAction, RecordingArtifact};

/// Records kept before the oldest is evicted. Deep enough to cover a work
/// session's backlog, bounded so a chatty application cannot grow the
/// compositor's heap without limit.
pub const MAX_HISTORY: usize = 64;

const SENDER_MUTE_MS: u64 = 60 * 60 * 1_000;

/// Snapshot for the action offered by a particular notification row.
/// A replacement or elapsed deadline must never change what a keypress does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderMute {
    app: String,
    until_ms: Option<u64>,
}

impl SenderMute {
    pub(crate) fn sender_name(&self) -> &str {
        &self.app
    }

    pub(crate) fn quiet_label(&self) -> Option<String> {
        quiet_label(self.until_ms?)
    }

    pub(crate) fn hint(&self) -> &'static str {
        if self.until_ms.is_some() {
            "m unmute"
        } else {
            "m mute 1h"
        }
    }
}

pub(crate) fn quiet_label(until_ms: u64) -> Option<String> {
    let deadline = chrono::DateTime::from_timestamp_millis(i64::try_from(until_ms).ok()?)?;
    Some(format!(
        "Quiet until {}",
        deadline.with_timezone(&chrono::Local).format("%H:%M")
    ))
}

fn mute_active(until_ms: u64, now_ms: u64) -> bool {
    // A wall clock adjustment before the start cannot extend a mute.
    (1..=SENDER_MUTE_MS).contains(&until_ms.saturating_sub(now_ms))
}

/// Where the history lives across restarts, under the user's data directory.
pub const HISTORY_FILE: &str = "notification-history";

/// On-disk schema version. A file carrying anything else is not read, so a
/// future migration starts from a clean, explicit break.
const HISTORY_FILE_VERSION: u32 = 1;

/// Per-record allowance the file size check on load is built from. A record
/// holds at most three [`MAX_TEXT_CHARS`]-character texts, [`MAX_ACTIONS`]
/// [`MAX_LABEL_CHARS`]-character labels and as many
/// [`MAX_ACTION_KEY_CHARS`]-character keys, which at the widest JSON escaping
/// comes to a little over 4 KiB (`history_written_by_this_version_always_loads`
/// pins it) — so the writer can never produce a file the loader refuses.
const MAX_HISTORY_RECORD_BYTES: u64 = 8192;

/// Largest history file read back; a larger one is rejected like any other
/// special or damaged source.
const MAX_HISTORY_BYTES: u64 = MAX_HISTORY as u64 * MAX_HISTORY_RECORD_BYTES + 1024;

static HISTORY_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Longest summary/body kept; the panel does not wrap.
const MAX_TEXT_CHARS: usize = 96;

/// Actions kept from a sender's list. The strip is one line and the card is
/// as wide as its widest line, so a client offering a dozen buttons would
/// otherwise stretch the panel off the screen.
pub const MAX_ACTIONS: usize = 6;

/// Longest action label kept, for the same reason.
const MAX_LABEL_CHARS: usize = 20;

/// Longest action key kept. A key goes back to its sender verbatim over
/// `ActionInvoked`, so an over-long one is dropped rather than truncated — a
/// truncated key would name an action the sender never offered. Keys in the
/// wild are short identifiers; the cap is what lets a single record never
/// outgrow `MAX_HISTORY_RECORD_BYTES` and take the whole persisted history
/// with it on the next load.
pub const MAX_ACTION_KEY_CHARS: usize = 64;

/// The key the specification reserves for "the notification itself was
/// activated", rather than one of its buttons.
const DEFAULT_KEY: &str = "default";

/// One button a sender offered. Defined next to [`ToastNotification`] because
/// the toast card draws it too; re-exported so the existing module paths keep
/// working.
///
/// [`ToastNotification`]: crate::backend::api::ToastNotification
pub use crate::backend::api::NotificationAction;

/// Reason a notification left the history, matching the `NotificationClosed`
/// reason codes in the freedesktop notification specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The notification's timeout expired.
    Expired = 1,
    /// The user dismissed it.
    Dismissed = 2,
    /// A `CloseNotification` call or the `close_notification` IPC closed it.
    Requested = 3,
    /// Undefined/reserved — used when clearing the whole history.
    Undefined = 4,
}

impl CloseReason {
    #[must_use]
    pub fn code(self) -> u32 {
        self as u32
    }
}

/// A notification as the shell remembers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRecord {
    /// Identifier handed back to the sender; never zero.
    pub id: u32,
    /// Sending application, when it identified itself.
    pub app: String,
    pub summary: String,
    pub body: String,
    /// 0 low, 1 normal, 2 critical — same scale as [`crate::backend::api::ToastNotification`].
    pub urgency: u8,
    /// Wall-clock milliseconds since the Unix epoch when the record was posted.
    pub posted_unix_ms: u64,
    /// True when Do-Not-Disturb or a sender mute suppressed the toast.
    /// The notification center keeps these records for later review.
    pub suppressed: bool,
    /// The buttons the sender offered, in the order it offered them — the
    /// specification requires that order to be the display order.
    pub actions: Vec<NotificationAction>,
    /// A locally generated recording action, pinned to this session's artifact.
    #[serde(skip)]
    recording_artifact: Option<RecordingArtifact>,
}

impl NotificationRecord {
    /// Copy only the text already retained in history. Keep action labels,
    /// opaque keys, timestamps and presentation marks out of the payload.
    pub(super) fn copy_text(&self) -> Option<String> {
        let mut text = String::new();
        for field in [&self.app, &self.summary, &self.body] {
            if !field.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(field);
            }
        }
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(test)]
impl NotificationRecord {
    pub(super) fn assert_recording(&self, body: &str, target: Option<&RecordingArtifact>) {
        assert_eq!(self.body, sanitize(body));
        assert_eq!(self.recording_artifact.as_ref(), target);
    }
}

/// A posting request, before the center assigns an identifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationRequest {
    pub app: String,
    pub summary: String,
    pub body: String,
    pub urgency: u8,
    /// Replace this identifier in place instead of appending, when it is still
    /// in the history. Zero means "new notification", per the specification.
    pub replaces_id: u32,
    pub actions: Vec<NotificationAction>,
}

#[derive(Clone, Copy, Debug)]
struct QuietTimer {
    deadline: Instant,
    until_ms: u64,
}

/// Bounded, ordered notification history. Oldest record first.
#[derive(Debug, Default)]
pub struct NotificationCenter {
    records: VecDeque<NotificationRecord>,
    next_id: u32,
    /// Identifiers the cap pushed out since the last [`Self::take_evicted`].
    /// Each still owes its sender a close.
    evicted: Vec<u32>,
    /// The configuration's Do-Not-Disturb value the runtime toggle was last
    /// reconciled with; `None` until the configuration has been seen.
    config_do_not_disturb: Option<bool>,
    /// Only a session that turned DND on may turn it back off.
    quiet_timer: Option<QuietTimer>,
    /// Session-only deadlines by exact displayed sender. History may change
    /// independently, so cap these even if all muted rows have been removed.
    muted_senders: BTreeMap<String, u64>,
    /// Where the history is written back. `None` for an in-memory center —
    /// tests, or one that never loaded — which persists nothing.
    path: Option<PathBuf>,
    /// The thread that owns the file, started by the first save.
    writer: Option<HistoryWriter>,
}

fn sanitize(text: &str) -> String {
    sanitize_chars(text.chars(), MAX_TEXT_CHARS)
}

fn sanitize_chars(chars: impl IntoIterator<Item = char>, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(limit);
    let mut output_chars = 0;
    // Whitespace cannot be emitted until a later non-whitespace character
    // proves it is internal rather than trailing. Only a bounded prefix is
    // needed: once it would cross the visible limit, one more non-whitespace
    // character is enough to decide the ellipsis.
    let mut pending_whitespace = Vec::with_capacity(limit + 1);

    for ch in chars {
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() {
            if !out.is_empty() && pending_whitespace.len() < limit + 1 - output_chars {
                pending_whitespace.push(ch);
            }
            continue;
        }

        for whitespace in pending_whitespace.drain(..) {
            if push_sanitized_char(&mut out, &mut output_chars, whitespace, limit) {
                return out;
            }
        }
        if push_sanitized_char(&mut out, &mut output_chars, ch, limit) {
            return out;
        }
    }
    out
}

fn push_sanitized_char(out: &mut String, output_chars: &mut usize, ch: char, limit: usize) -> bool {
    if *output_chars == limit {
        let _ = out.pop();
        out.push('\u{2026}');
        return true;
    }
    out.push(ch);
    *output_chars += 1;
    false
}

/// Trim a sender's action list to what the panel can show and the user can
/// act on.
///
/// An action with no key is dropped: invoking it would hand the sender back
/// an empty string, which tells it nothing. A blank label falls back to the
/// key, because a chip with no text is one the user cannot aim at. Repeated
/// keys are kept, both of them: dropping one would shift every later label
/// onto the wrong chip, and a sender that offered a duplicate cannot tell
/// them apart anyway.
fn sanitize_actions(actions: &[NotificationAction]) -> Vec<NotificationAction> {
    sanitize_action_iter(actions.iter())
}

/// Whether a sender's opaque key can be kept: non-blank and short enough
/// to persist. Shared by the flat-list decoder and the record sanitizer so
/// both count the same entries against the cap and the `default` rescue.
fn action_key_is_usable(key: &str) -> bool {
    !key.trim().is_empty() && key.chars().nth(MAX_ACTION_KEY_CHARS).is_none()
}

fn sanitize_action_iter<'a>(
    actions: impl IntoIterator<Item = &'a NotificationAction>,
) -> Vec<NotificationAction> {
    let mut kept = Vec::with_capacity(MAX_ACTIONS);
    for action in actions {
        let key = action.key.as_str();
        if !action_key_is_usable(key) {
            continue;
        }

        // Once the visible slots are full, only the first later `default`
        // can affect the result. Do not sanitize or allocate ignored labels.
        if kept.len() == MAX_ACTIONS && key != DEFAULT_KEY {
            continue;
        }
        let mut label = sanitize_label(&action.label);
        if label.is_empty() {
            // The key remains exact for ActionInvoked, but its fallback label
            // has the same one-line 20-character contract as any other label.
            label = sanitize_label(key);
        }
        let action = NotificationAction {
            key: key.to_string(),
            label,
        };
        if kept.len() < MAX_ACTIONS {
            let is_default = action.key == DEFAULT_KEY;
            kept.push(action);
            if kept.len() == MAX_ACTIONS
                && (is_default || kept.iter().any(|action| action.key == DEFAULT_KEY))
            {
                return kept;
            }
        } else {
            kept[MAX_ACTIONS - 1] = action;
            return kept;
        }
    }
    kept
}

fn sanitize_label(text: &str) -> String {
    sanitize_chars(text.chars(), MAX_LABEL_CHARS)
}

/// Decode the `actions` argument of a `notify` request.
///
/// D-Bus hands the list over flat — `[key, label, key, label, …]` — and this
/// is the only place that layout is understood. A trailing key with no label
/// is kept: a lone malformed `["open"]` must still be invokable.
///
/// Falls back to the older `default_action` string when no list is offered,
/// so a `jwm-bridge` installed before this change keeps working: the bridge
/// is installed separately from the compositor and mismatched pairs are
/// normal.
#[must_use]
pub fn parse_action_args(args: &serde_json::Value) -> Vec<NotificationAction> {
    if let Some(actions) = args.get("actions") {
        // An explicit empty list withdraws the previous buttons. A stale
        // legacy key must not become invokable on the replacement.
        return actions
            .as_array()
            .filter(|items| !items.is_empty())
            .map(|items| parse_flat_actions(items))
            .unwrap_or_default();
    }
    args.get("default_action")
        .and_then(serde_json::Value::as_str)
        .filter(|key| action_key_is_usable(key))
        .map(|key| {
            vec![NotificationAction {
                key: key.to_string(),
                label: String::new(),
            }]
        })
        .unwrap_or_default()
}

fn parse_flat_actions(items: &[serde_json::Value]) -> Vec<NotificationAction> {
    let mut kept = Vec::with_capacity(MAX_ACTIONS);
    for pair in items.chunks(2) {
        let key = pair[0].as_str().unwrap_or_default();
        if !action_key_is_usable(key) {
            continue;
        }
        if kept.len() == MAX_ACTIONS && key != DEFAULT_KEY {
            continue;
        }
        let action = NotificationAction {
            key: key.to_string(),
            label: pair
                .get(1)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        if kept.len() < MAX_ACTIONS {
            let is_default = key == DEFAULT_KEY;
            kept.push(action);
            if kept.len() == MAX_ACTIONS
                && (is_default || kept.iter().any(|action| action.key == DEFAULT_KEY))
            {
                return kept;
            }
        } else {
            kept[MAX_ACTIONS - 1] = action;
            return kept;
        }
    }
    kept
}

/// Where a row's action cursor starts.
///
/// The reserved `default` key wherever it sits, else the first action. This
/// is the whole of the rule the bridge used to apply before it threw the rest
/// of the list away, so a notification offering one action, or offering an
/// explicit `default`, behaves exactly as it did.
#[must_use]
pub fn default_action_index(actions: &[NotificationAction]) -> usize {
    actions
        .iter()
        .position(|action| action.key == DEFAULT_KEY)
        .unwrap_or(0)
}

/// A replacement can reorder or relabel buttons while the center is open.
/// Follow the sender's exact key. For duplicate keys, prefer the same label
/// and then the nearest slot, so an unrelated post leaves the cursor still.
pub(crate) fn refreshed_action_index(
    previous: &[NotificationAction],
    cursor: usize,
    actions: &[NotificationAction],
) -> usize {
    let Some(selected) = previous.get(cursor) else {
        return default_action_index(actions);
    };
    actions
        .iter()
        .enumerate()
        .filter(|(_, action)| action.key == selected.key)
        .min_by_key(|(index, action)| (action.label != selected.label, index.abs_diff(cursor)))
        .map_or_else(|| default_action_index(actions), |(index, _)| index)
}

/// The pieces an action strip is drawn from. Pointer hit-testing measures
/// these (see `system_ui::notification_chip_at_x`), so [`action_strip`] must
/// stay exactly their concatenation: the gutter, then the chips with `gap`
/// between neighbors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionStripParts {
    /// Everything drawn before the first chip.
    pub gutter: String,
    /// One entry per action, in the order the chips are drawn.
    pub chips: Vec<String>,
    /// What separates two chips.
    pub gap: &'static str,
}

/// The parts [`action_strip`] joins: gutter, chips, and the gap between
/// them.
#[must_use]
pub fn action_strip_parts(actions: &[NotificationAction], cursor: usize) -> ActionStripParts {
    let chips = actions
        .iter()
        .enumerate()
        .map(|(index, action)| {
            let marker = if index == cursor { "*" } else { " " };
            format!("{marker}{} {}", index + 1, action.label)
        })
        .collect();
    ActionStripParts {
        gutter: "      > ".to_string(),
        chips,
        gap: "   ",
    }
}

/// The chip line drawn under the selected row: numbered labels, with the one
/// under the cursor marked.
#[must_use]
pub fn action_strip(actions: &[NotificationAction], cursor: usize) -> String {
    let parts = action_strip_parts(actions, cursor);
    format!("{}{}", parts.gutter, parts.chips.join(parts.gap))
}

/// Where the runtime Do-Not-Disturb toggle lands once the configuration is
/// (re)applied. The toggle is the user's most recent word and survives a
/// reload that did not touch the setting; a configuration whose value moved
/// — an edit to the file, a `set_config` — is newer than the toggle and wins.
/// With no earlier value to compare against, the configuration is adopted.
#[must_use]
pub fn do_not_disturb_after_config_apply(
    runtime: bool,
    previous_config: Option<bool>,
    config: bool,
) -> bool {
    match previous_config {
        Some(previous) if previous == config => runtime,
        _ => config,
    }
}

/// Whether one of jwm's own toasts — a reload result, a recording state —
/// may be shown. Do-Not-Disturb holds back everything but critical news: the
/// user asked for a quiet screen, and a reload that failed is the one thing
/// they would rather hear now than find in a log.
#[must_use]
pub fn system_toast_allowed(do_not_disturb: bool, urgency: u8) -> bool {
    !do_not_disturb || urgency >= 2
}

pub(super) fn groupable_sender(app: &str) -> bool {
    !app.is_empty() && !(app.ends_with('…') && app.chars().count() == MAX_TEXT_CHARS)
}

impl NotificationCenter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn muted_until(&self, app: &str, now_ms: u64) -> Option<u64> {
        self.muted_senders
            .get(app)
            .copied()
            .filter(|until| mute_active(*until, now_ms))
    }

    pub(crate) fn sender_mute(
        &self,
        record: &NotificationRecord,
        now_ms: u64,
    ) -> Option<SenderMute> {
        let app = &record.app;
        // Truncated sender names could alias unrelated applications.
        if !groupable_sender(app) {
            return None;
        }
        Some(SenderMute {
            app: app.clone(),
            until_ms: self.muted_until(app, now_ms),
        })
    }

    pub(crate) fn toggle_sender_mute(
        &mut self,
        id: u32,
        shown: &SenderMute,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        self.muted_senders
            .retain(|_, until| mute_active(*until, now_ms));
        if self.get(id).is_none_or(|row| row.app != shown.app)
            || self.muted_until(&shown.app, now_ms) != shown.until_ms
        {
            // In particular, an expired "unmute" should only refresh the row.
            return Ok(());
        }
        if shown.until_ms.is_some() {
            self.muted_senders.remove(&shown.app);
        } else if self.muted_senders.len() >= MAX_HISTORY {
            return Err("Mute list full. Unmute a sender first.");
        } else {
            self.muted_senders
                .insert(shown.app.clone(), now_ms.saturating_add(SENDER_MUTE_MS));
        }
        Ok(())
    }

    /// Allocate the next identifier. Zero is reserved by the specification for
    /// "not a notification", so the counter skips it on wrap, as well as
    /// identifiers still present in the bounded history.
    fn allocate_id(&mut self) -> u32 {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            if !self.records.iter().any(|record| record.id == self.next_id) {
                return self.next_id;
            }
        }
    }

    /// Record a notification and return its identifier.
    ///
    /// `replaces_id` updates that record in place, keeping its position and
    /// identifier, which is how progress notifications stay a single row.
    /// Otherwise the record is appended and the oldest is evicted once the
    /// history is full.
    pub fn push(
        &mut self,
        request: &NotificationRequest,
        posted_unix_ms: u64,
        suppressed: bool,
    ) -> u32 {
        let app = sanitize(&request.app);
        // Retire observed expiries permanently, even if the clock later
        // steps back into an old mute interval.
        self.muted_senders
            .retain(|_, until| mute_active(*until, posted_unix_ms));
        let suppressed =
            suppressed || (request.urgency < 2 && self.muted_senders.contains_key(&app));
        if request.replaces_id != 0
            && let Some(existing) = self
                .records
                .iter_mut()
                .find(|record| record.id == request.replaces_id)
        {
            existing.app = app;
            existing.summary = sanitize(&request.summary);
            existing.body = sanitize(&request.body);
            existing.urgency = request.urgency.min(2);
            existing.posted_unix_ms = posted_unix_ms;
            existing.suppressed = suppressed;
            // Replacement overwrites the buttons too: a progress
            // notification that stops offering Cancel stops showing it.
            existing.actions = sanitize_actions(&request.actions);
            existing.recording_artifact = None;
            return existing.id;
        }

        let id = self.allocate_id();
        self.records.push_back(NotificationRecord {
            id,
            app,
            summary: sanitize(&request.summary),
            body: sanitize(&request.body),
            urgency: request.urgency.min(2),
            posted_unix_ms,
            suppressed,
            actions: sanitize_actions(&request.actions),
            recording_artifact: None,
        });
        while self.records.len() > MAX_HISTORY {
            if let Some(evicted) = self.records.pop_front() {
                self.evicted.push(evicted.id);
            }
        }
        id
    }

    /// Identifiers the history cap evicted since the last call. None of them
    /// was closed on its way out — a toast expiring closes nothing — and the
    /// executor owes each sender the one `notification/closed` the contract
    /// promises.
    pub fn take_evicted(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.evicted)
    }

    /// Reconcile the runtime Do-Not-Disturb toggle with a freshly applied
    /// configuration (see [`do_not_disturb_after_config_apply`]) and remember
    /// the configuration's value as the baseline for the next apply.
    pub fn reconcile_do_not_disturb(&mut self, runtime: bool, config: bool) -> bool {
        let next = do_not_disturb_after_config_apply(runtime, self.config_do_not_disturb, config);
        // A changed config owns the setting even when the new value is
        // already true thanks to our timer.
        if self.config_do_not_disturb != Some(config) {
            self.clear_quiet_timer();
        }
        self.config_do_not_disturb = Some(config);
        next
    }

    pub(crate) fn quiet_until(&self) -> Option<u64> {
        self.quiet_timer.map(|timer| timer.until_ms)
    }

    pub(crate) fn clear_quiet_timer(&mut self) {
        self.quiet_timer = None;
    }

    pub(crate) fn quiet_wakeup(&self, now: Instant) -> Option<Duration> {
        self.quiet_timer
            .map(|timer| timer.deadline.saturating_duration_since(now))
    }

    /// Drop one record. Returns false when the identifier is unknown, which
    /// the IPC surface reports back instead of silently succeeding.
    pub fn close(&mut self, id: u32) -> bool {
        let Some(index) = self.records.iter().position(|record| record.id == id) else {
            return false;
        };
        self.records.remove(index);
        true
    }

    /// Drop every record, returning how many were removed.
    pub fn clear(&mut self) -> usize {
        let count = self.records.len();
        self.records.clear();
        count
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[must_use]
    pub fn get(&self, id: u32) -> Option<&NotificationRecord> {
        self.records.iter().find(|record| record.id == id)
    }

    /// Newest first — the order the notification center lists them.
    pub fn recent(&self) -> impl Iterator<Item = &NotificationRecord> {
        self.records.iter().rev()
    }

    /// Emit each sender once in newest-first order. Only the expanded
    /// group needs a second pass to gather its members. Empty or truncated
    /// names cannot identify a sender and always keep their own rows.
    pub(super) fn grouped_recent(
        &self,
        expanded: Option<u32>,
        selected: Option<u32>,
    ) -> Vec<&NotificationRecord> {
        let expanded = expanded.and_then(|id| self.get(id));
        let selected = selected.and_then(|id| self.get(id));
        let mut seen = std::collections::HashSet::with_capacity(self.len());
        let mut grouped = Vec::with_capacity(self.len());
        for record in self.recent() {
            if !groupable_sender(&record.app) {
                grouped.push(record);
            } else if seen.insert(record.app.as_str()) {
                if expanded.is_some_and(|r| r.app == record.app) {
                    grouped.extend(self.recent().filter(|r| r.app == record.app));
                } else {
                    // If a newer post lands in the selected stack, keep
                    // Enter on the exact message the user was reading.
                    grouped.push(selected.filter(|r| r.app == record.app).unwrap_or(record));
                }
            }
        }
        grouped
    }

    /// Read the history back from disk. A missing file is an empty history,
    /// and so is an unreadable or malformed one — with a warning, because
    /// the notification center must work regardless of what is on disk.
    ///
    /// Also notes the configuration's Do-Not-Disturb value: the runtime
    /// toggle starts on it (`Jwm::new`), and a later configuration apply
    /// must compare against what the toggle started from.
    ///
    /// A test build starts from an in-memory center instead: every `Jwm` a
    /// test builds through the production constructor lands here, and any
    /// test that posts, closes or clears a notification would otherwise
    /// write the developer's real `$XDG_DATA_HOME/jwm` history. The
    /// Do-Not-Disturb seed is kept in both builds.
    #[must_use]
    pub fn load() -> Self {
        // Without an absolute data directory the center stays in memory
        // rather than writing previews into the working directory or /tmp.
        #[cfg(not(test))]
        let mut center =
            history_path().map_or_else(Self::default, |path| Self::load_from_path(&path));
        #[cfg(test)]
        let mut center = Self::default();
        let config = crate::config::CONFIG.load();
        center.config_do_not_disturb = Some(config.behavior().do_not_disturb);
        center
    }

    /// The center writes back to where it was read from.
    fn load_from_path(path: &Path) -> Self {
        let mut center = match read_history(path) {
            Ok(text) => parse_history(&text).unwrap_or_else(|| {
                log::warn!(
                    "notification history at {} is not a v{HISTORY_FILE_VERSION} file; starting empty",
                    path.display()
                );
                Self::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                log::warn!(
                    "notification history at {} cannot be read: {error}; starting empty",
                    path.display()
                );
                Self::default()
            }
        };
        center.path = Some(path.to_path_buf());
        center
    }

    /// Queue the history for its writer thread. A write is a rename plus an
    /// fsync of the file and of its directory — tens of milliseconds on a
    /// busy disk — and the posting path used to run one inline, on the
    /// compositor thread, for every notification, close and clear. Now it
    /// only copies the records: the thread folds a burst (a progress
    /// notification updating ten times a second) into one write per
    /// `HISTORY_WRITE_WINDOW`, and [`Self::flush`] lands the last one at
    /// shutdown. At most one unwritten copy is ever held — a newer save
    /// replaces it — so a stalled disk cannot grow the backlog. An in-memory
    /// center has nowhere to write and does nothing.
    pub fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let snapshot = HistorySnapshot {
            records: self.records.iter().cloned().collect(),
            next_id: self.next_id,
        };
        if self.writer.is_none() {
            match HistoryWriter::spawn(path.clone()) {
                Ok(writer) => self.writer = Some(writer),
                Err(error) => {
                    log::warn!("notifications: no history writer thread ({error}); writing inline");
                    write_history_now(&path, &snapshot);
                    return;
                }
            }
        }
        let rejected = match self.writer.as_ref() {
            Some(writer) => writer.send(snapshot).err(),
            None => Some(snapshot),
        };
        if let Some(snapshot) = rejected {
            // The slot only closes early when its thread ended, so this is
            // one that died. Do not lose the change; the next save starts
            // anew.
            self.writer = None;
            write_history_now(&path, &snapshot);
        }
    }

    /// Land whatever the writer thread still holds. Shutdown and restart call
    /// this so a notification posted a moment earlier is in the file the next
    /// process reads.
    pub fn flush(&mut self) {
        if let Some(writer) = self.writer.take() {
            let written = writer.finish();
            log::debug!("notifications: history writer landed {written} snapshot(s)");
        }
    }
}

/// Compact age label: `now`, `4m`, `2h`, `3d`. Clock jumps backwards (NTP
/// steps, suspend) read as `now` rather than a negative age.
#[must_use]
pub fn format_age(now_unix_ms: u64, posted_unix_ms: u64) -> String {
    let seconds = now_unix_ms.saturating_sub(posted_unix_ms) / 1000;
    if seconds < 60 {
        return "now".to_string();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    format!("{}d", hours / 24)
}

/// Icon for an urgency level, matching the toast accent stripe.
#[must_use]
pub fn urgency_icon(urgency: u8) -> &'static str {
    match urgency {
        0 => "\u{f0f3}", // fa-bell, low
        2 => "\u{f071}", // fa-exclamation-triangle, critical
        _ => "\u{f0a2}", // fa-bell-o, normal
    }
}

/// One notification-center row: icon, app/summary, body preview, and age.
#[must_use]
pub fn panel_row(record: &NotificationRecord, now_unix_ms: u64) -> String {
    panel_row_style(record, now_unix_ms, false)
}

/// Presentation without icon-font dependencies for the native system panel.
pub(crate) fn panel_row_plain(
    record: &NotificationRecord,
    now_unix_ms: u64,
    sender: Option<&SenderMute>,
) -> String {
    let row = panel_row_style(record, now_unix_ms, true);
    if let Some(label) = sender.and_then(SenderMute::quiet_label) {
        return format!("[{}] {row}", label.to_lowercase());
    }
    row
}

fn panel_row_style(record: &NotificationRecord, now_unix_ms: u64, plain: bool) -> String {
    let icon = if plain {
        match record.urgency {
            0 => ".",
            2 => "!",
            _ => "-",
        }
    } else {
        urgency_icon(record.urgency)
    };
    let age = format_age(now_unix_ms, record.posted_unix_ms);
    let headline = if record.summary.is_empty() {
        record.body.clone()
    } else {
        record.summary.clone()
    };
    let detail = if record.summary.is_empty() {
        String::new()
    } else if record.body.is_empty() {
        String::new()
    } else {
        format!("  \u{2014}  {}", record.body)
    };
    let app = if record.app.is_empty() {
        String::new()
    } else {
        format!("[{}] ", record.app)
    };
    let muted = match (record.suppressed, plain) {
        (true, true) => " [muted]",
        (true, false) => " \u{f1f6}",
        _ => "",
    };
    // Before the age, so a row with buttons is discoverable without having to
    // select it and see whether a strip appears.
    let has_actions = match (record.actions.is_empty(), plain) {
        (true, _) => "",
        (false, true) => " >",
        (false, false) => " \u{f0a9}",
    };
    format!("{icon}  {app}{headline}{detail}{muted}{has_actions}   {age}")
}

/// The `notification/posted` payload: the record as the history keeps it,
/// never the request's raw text. The event fans out to every subscriber, and
/// a body near the IPC message limit would push each of their outbound
/// buffers over it and disconnect the bar and the bridge alike.
#[must_use]
pub fn posted_event_payload(record: &NotificationRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "app": record.app,
        "summary": record.summary,
        "body": record.body,
        "urgency": record.urgency,
        "suppressed": record.suppressed,
    })
}

/// Wall-clock milliseconds since the Unix epoch, saturating at zero if the
/// system clock predates the epoch.
#[must_use]
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

// -------------------------------------------------------------------------
// Persistence
// -------------------------------------------------------------------------

/// The history on disk: oldest record first, matching the in-memory order,
/// with the identifier counter so records restored from a previous run and
/// notifications posted after it can never share an identifier.
#[derive(Serialize, Deserialize)]
struct HistoryFile {
    version: u32,
    next_id: u32,
    notifications: Vec<NotificationRecord>,
}

/// Serialize the history as a versioned JSON document, keeping at most the
/// newest [`MAX_HISTORY`] records.
#[must_use]
pub fn serialize_history<'a>(
    records: impl IntoIterator<Item = &'a NotificationRecord>,
    next_id: u32,
) -> String {
    let mut kept: Vec<&NotificationRecord> = records.into_iter().collect();
    let overflow = kept.len().saturating_sub(MAX_HISTORY);
    kept.drain(..overflow);
    let file = HistoryFile {
        version: HISTORY_FILE_VERSION,
        next_id,
        notifications: kept
            .into_iter()
            .cloned()
            .map(|mut record| {
                if record.recording_artifact.is_some() {
                    record.actions.clear();
                }
                record
            })
            .collect(),
    };
    serde_json::to_string(&file).unwrap_or_else(|_| {
        // Strings, integers and vectors cannot fail to serialize; should that
        // ever change, an empty history still beats not writing at all.
        format!("{{\"version\":{HISTORY_FILE_VERSION},\"next_id\":{next_id},\"notifications\":[]}}")
    })
}

/// Parse a history file back into a center. Anything that is not a
/// well-formed v1 document — corrupt JSON, a missing or mismatched version —
/// is `None`, which the loader reports as an empty history.
///
/// Records are re-checked against the posting-time bounds rather than
/// trusted: the file is user-writable, so what lands in memory must satisfy
/// the same invariants as a record that arrived over IPC.
#[must_use]
pub fn parse_history(text: &str) -> Option<NotificationCenter> {
    let file: HistoryFile = serde_json::from_str(text).ok()?;
    if file.version != HISTORY_FILE_VERSION {
        return None;
    }
    // Oldest first on disk too, so an over-cap file keeps the newest records.
    let skip = file.notifications.len().saturating_sub(MAX_HISTORY);
    let mut next_id = file.next_id;
    let mut records = VecDeque::with_capacity(file.notifications.len() - skip);
    for mut record in file.notifications.into_iter().skip(skip) {
        // Zero is the specification's "not a notification"; a record holding
        // it would answer to lookups no client was ever handed.
        if record.id == 0 {
            continue;
        }
        // The counter must stay ahead of every restored identifier, whatever
        // the file claims.
        next_id = next_id.max(record.id);
        record.app = sanitize(&record.app);
        record.summary = sanitize(&record.summary);
        record.body = sanitize(&record.body);
        record.urgency = record.urgency.min(2);
        record.actions = sanitize_actions(&record.actions);
        // A restored identifier names exactly one notification. Keep the
        // newest occurrence, matching the on-disk oldest-first order.
        records.retain(|existing: &NotificationRecord| existing.id != record.id);
        records.push_back(record);
    }
    Some(NotificationCenter {
        records,
        next_id,
        ..NotificationCenter::default()
    })
}

fn read_history(path: &Path) -> io::Result<String> {
    // O_NONBLOCK matters for a path unexpectedly replaced with a FIFO: the
    // regular-file check can then reject it without waiting for a writer.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "notification history source is not a regular file: {}",
                path.display()
            ),
        ));
    }
    if metadata.len() > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "notification history file exceeds its size limit",
        ));
    }

    // Keep the descriptor bounded too: metadata may be stale by the time the
    // read starts. The sentinel byte distinguishes an exact-limit file.
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_HISTORY_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "notification history file exceeds its size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn create_history_temporary(
    mut candidate: impl FnMut() -> std::path::PathBuf,
) -> io::Result<(std::path::PathBuf, fs::File)> {
    for _ in 0..128 {
        let path = candidate();
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "notification history temporary candidates exhausted",
    ))
}

fn atomic_write_history(path: &Path, contents: &[u8]) -> io::Result<()> {
    atomic_write_history_with_sequence(path, contents, || {
        HISTORY_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed)
    })
}

fn atomic_write_history_with_sequence(
    path: &Path,
    contents: &[u8],
    mut next_sequence: impl FnMut() -> u64,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let (temporary, mut file) = create_history_temporary(|| {
        let sequence = next_sequence();
        parent.join(format!(
            ".{HISTORY_FILE}.tmp-{}-{sequence}",
            std::process::id()
        ))
    })?;

    let result: io::Result<()> = (|| {
        // `mode` is still filtered through the process umask. Set the final
        // private mode explicitly before the inode becomes visible at `path`.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    // Once rename publishes the inode, this invocation no longer owns the
    // temporary pathname. A later directory-sync error must not remove a
    // different writer's newly created file at the same pathname.
    result?;
    fs::File::open(parent)?.sync_all()
}

/// Longest a change waits to reach the disk. Changes inside one window share
/// a write, so a burst costs the disk one rename-and-fsync rather than one
/// per notification; a crash inside the window loses at most that much.
const HISTORY_WRITE_WINDOW: Duration = Duration::from_secs(1);

/// The records as handed to the writer thread.
#[derive(Debug)]
struct HistorySnapshot {
    records: Vec<NotificationRecord>,
    next_id: u32,
}

/// What the writer thread has been handed and not yet taken.
#[derive(Debug, Default)]
struct HistoryMailbox {
    /// The newest snapshot not yet written. Only the newest is ever worth
    /// writing, so a newer one replaces it rather than queueing behind it.
    pending: Option<HistorySnapshot>,
    /// No more snapshots will be taken: the owner is flushing, or the thread
    /// is gone.
    closed: bool,
}

/// A latest-only hand-off between the posting path and the writer thread.
///
/// This used to be an unbounded channel. The writer only drains while it is
/// waiting, not while it sits in a write's fsyncs, so on a disk that stalls
/// (NFS, a busy HDD) every post, close and clear queued another full copy of
/// the history — up to `MAX_HISTORY` records each — in the compositor's
/// memory for as long as the stall lasted. One slot holds at most one
/// snapshot, whatever the disk does.
#[derive(Debug, Default)]
struct HistorySlot {
    mailbox: std::sync::Mutex<HistoryMailbox>,
    ready: std::sync::Condvar,
}

impl HistorySlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, HistoryMailbox> {
        // The lock is never held across a write, so a poisoned one means a
        // panic between two field assignments; the mailbox is still usable.
        self.mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hand over `snapshot`, dropping any older one still waiting. It comes
    /// back when the slot is closed: the thread is gone, or finishing.
    fn put(&self, snapshot: HistorySnapshot) -> Result<(), HistorySnapshot> {
        let mut mailbox = self.lock();
        if mailbox.closed {
            return Err(snapshot);
        }
        mailbox.pending = Some(snapshot);
        drop(mailbox);
        self.ready.notify_one();
        Ok(())
    }

    /// Take no more snapshots; the one already waiting is still written.
    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }

    /// How many snapshots wait unwritten — never more than one.
    #[cfg(test)]
    fn waiting(&self) -> usize {
        usize::from(self.lock().pending.is_some())
    }

    /// Block until a snapshot waits; `None` once the slot is closed and
    /// drained.
    fn take_first(&self) -> Option<HistorySnapshot> {
        let mut mailbox = self.lock();
        loop {
            if let Some(snapshot) = mailbox.pending.take() {
                return Some(snapshot);
            }
            if mailbox.closed {
                return None;
            }
            mailbox = self
                .ready
                .wait(mailbox)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Keep taking newer snapshots until `deadline`, or until the slot
    /// closes; the newest is the one worth writing.
    fn newest_within(&self, mut latest: HistorySnapshot, deadline: Instant) -> HistorySnapshot {
        let mut mailbox = self.lock();
        loop {
            if let Some(newer) = mailbox.pending.take() {
                latest = newer;
            }
            let now = Instant::now();
            // Closed ends the wait early: flush must not sit out the window.
            if mailbox.closed || now >= deadline {
                return latest;
            }
            mailbox = self
                .ready
                .wait_timeout(mailbox, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

/// The thread that owns the history file. It takes snapshots through a
/// [`HistorySlot`], collects whatever else arrives within
/// [`HISTORY_WRITE_WINDOW`] of the first, and writes only the newest;
/// closing the slot ends the wait early and the final snapshot lands before
/// the thread exits, which is how [`NotificationCenter::flush`] — and a
/// plain drop — flush.
#[derive(Debug)]
struct HistoryWriter {
    slot: Arc<HistorySlot>,
    thread: Option<thread::JoinHandle<()>>,
    /// Snapshots that reached the disk.
    writes: Arc<AtomicU64>,
}

impl HistoryWriter {
    fn spawn(path: PathBuf) -> io::Result<Self> {
        let slot = Arc::new(HistorySlot::default());
        let writes = Arc::new(AtomicU64::new(0));
        let thread_slot = Arc::clone(&slot);
        let written = Arc::clone(&writes);
        let thread = thread::Builder::new()
            .name("jwm-notification-history".to_string())
            .spawn(move || {
                write_history_snapshots(
                    &thread_slot,
                    HISTORY_WRITE_WINDOW,
                    |snapshot| write_history_now(&path, snapshot),
                    &written,
                );
            })?;
        Ok(Self {
            slot,
            thread: Some(thread),
            writes,
        })
    }

    /// Hand the thread a snapshot. It comes back when the thread is gone.
    fn send(&self, snapshot: HistorySnapshot) -> Result<(), HistorySnapshot> {
        self.slot.put(snapshot)
    }

    /// Close the slot, wait for the last snapshot to land, and report how
    /// many were written.
    fn finish(mut self) -> u64 {
        self.join();
        self.writes.load(Ordering::Relaxed)
    }

    fn join(&mut self) {
        // Closing the slot is what ends the loop, so it goes first.
        self.slot.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        self.join();
    }
}

/// The writer loop. `write` lands one snapshot and says whether it reached
/// the disk; `window` is how long a first snapshot waits for newer ones.
fn write_history_snapshots(
    slot: &HistorySlot,
    window: Duration,
    mut write: impl FnMut(&HistorySnapshot) -> bool,
    writes: &AtomicU64,
) {
    /// Closes the slot however the loop ends — a panicking write included —
    /// so the posting path sees a dead thread as a refused hand-off and
    /// writes inline instead of parking snapshots nobody will take.
    struct CloseOnExit<'a>(&'a HistorySlot);

    impl Drop for CloseOnExit<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    let _close = CloseOnExit(slot);
    while let Some(first) = slot.take_first() {
        let latest = slot.newest_within(first, Instant::now() + window);
        if write(&latest) {
            writes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Serialize and write one snapshot. Failures are logged and dropped —
/// losing a snapshot is not worth interrupting a notification over.
fn write_history_now(path: &Path, snapshot: &HistorySnapshot) -> bool {
    let serialized = serialize_history(&snapshot.records, snapshot.next_id);
    match atomic_write_history(path, serialized.as_bytes()) {
        Ok(()) => true,
        Err(error) => {
            log::debug!("notifications: {}: {error}", path.display());
            false
        }
    }
}

// Test builds never resolve the real history file; see `NotificationCenter::load`.
#[cfg(not(test))]
fn history_path() -> Option<std::path::PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from);
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    history_path_from_dirs(xdg.as_deref(), home.as_deref())
}

/// Where the notification history lives, from the XDG data home and home
/// directory.
///
/// Notification previews can hold one-time codes and private messages. XDG
/// base directories must be absolute: an empty or relative `XDG_DATA_HOME`
/// (environment.d does not expand `~`) is ignored instead of resolving
/// against the compositor's working directory, and there is no shared `/tmp`
/// fallback another local user could pre-create. `None` keeps the history in
/// memory for the session, as the launcher does with its ranking.
fn history_path_from_dirs(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let base = xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share"))
        })?;
    Some(base.join("jwm").join(HISTORY_FILE))
}

impl crate::jwm::Jwm {
    /// A manual or configured DND session is never converted to a timer.
    pub(crate) fn start_notification_quiet(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        minutes: u8,
    ) {
        if self.do_not_disturb || !matches!(minutes, 15 | 30 | 60) {
            return;
        }
        let duration = Duration::from_secs(u64::from(minutes) * 60);
        self.features.notifications.quiet_timer = Some(QuietTimer {
            deadline: Instant::now() + duration,
            until_ms: now_unix_ms().saturating_add(duration.as_millis() as u64),
        });
        self.apply_do_not_disturb(backend, true, false);
    }

    pub(crate) fn end_notification_quiet(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        until_ms: u64,
    ) {
        if self.features.notifications.quiet_until() == Some(until_ms) {
            self.features.notifications.clear_quiet_timer();
            self.apply_do_not_disturb(backend, false, false);
        }
    }

    pub(crate) fn expire_notification_quiet(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        now: Instant,
    ) {
        // A wall-clock jump backwards cannot prolong the session. Check the
        // wall clock too on resume where CLOCK_MONOTONIC excludes sleep.
        if let Some(timer) = self.features.notifications.quiet_timer
            && (now >= timer.deadline || now_unix_ms() >= timer.until_ms)
        {
            self.end_notification_quiet(backend, timer.until_ms);
        }
    }

    /// Record a notification and show it as a native toast when allowed.
    /// Return the identifier the sender should use to replace or close it.
    ///
    /// This is the single entry point for both the `notify` IPC and the
    /// freedesktop bridge, so history, toast, and the `notification/posted`
    /// event can never disagree.
    pub(crate) fn post_notification(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        request: &NotificationRequest,
        timeout_ms: u32,
    ) -> u32 {
        self.post_notification_with_artifact(
            backend,
            request,
            timeout_ms,
            self.do_not_disturb,
            None,
        )
    }

    pub(super) fn post_recording_notification(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        request: &NotificationRequest,
        timeout_ms: u32,
        artifact: Option<RecordingArtifact>,
    ) {
        let suppressed = !system_toast_allowed(self.do_not_disturb, request.urgency);
        self.post_notification_with_artifact(backend, request, timeout_ms, suppressed, artifact);
    }

    fn post_notification_with_artifact(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        request: &NotificationRequest,
        timeout_ms: u32,
        suppressed: bool,
        artifact: Option<RecordingArtifact>,
    ) -> u32 {
        if self.features.system_ui.is_notification_center() {
            self.features.system_ui_button_down = None;
        }
        let id = self
            .features
            .notifications
            .push(request, now_unix_ms(), suppressed);
        if let Some(artifact) = artifact
            && let Some(record) = self.features.notifications.records.back_mut()
            && record.id == id
        {
            record.recording_artifact = Some(artifact);
        }
        // The cap evicts silently in the pure history. An evicted record was
        // never closed — its toast expiring closes nothing — and its sender
        // is still owed the one `NotificationClosed` the contract promises;
        // a later `CloseNotification` for it would find nothing to close.
        for evicted in self.features.notifications.take_evicted() {
            self.broadcast_ipc_event(
                "notification/closed",
                serde_json::json!({ "id": evicted, "reason": CloseReason::Undefined.code() }),
            );
        }
        self.features.notifications.save();

        // The center applies sender mutes after sanitizing the app name.
        // Use that same decision for the toast, event and stored history.
        let record = self.features.notifications.get(id);
        if let Some(record) = record.filter(|record| !record.suppressed) {
            let title = if request.summary.trim().is_empty() {
                request.app.clone()
            } else {
                request.summary.clone()
            };
            // The toast carries the record's sanitized sender and actions, so
            // the card can attribute the banner and its buttons invoke the
            // exact keys the history offers.
            backend.compositor_push_toast(crate::backend::api::ToastNotification {
                title,
                app: record.app.clone(),
                body: request.body.clone(),
                urgency: request.urgency.min(2),
                timeout_ms,
                actions: record.actions.clone(),
                notification_id: id,
            });
        }

        // The record, not the request: see `posted_event_payload`.
        let payload = record
            .map(posted_event_payload)
            .unwrap_or_else(|| serde_json::json!({ "id": id, "suppressed": suppressed }));
        self.broadcast_ipc_event("notification/posted", payload);
        // A center left open while a notification arrives would otherwise show
        // a stale list.
        self.refresh_open_notification_center();
        self.refresh_open_control_center();
        id
    }

    /// Show one of jwm's own toasts — no record, no sender — under the same
    /// Do-Not-Disturb rule a notification gets (see [`system_toast_allowed`]).
    /// Returns whether it was shown.
    pub(crate) fn push_system_toast(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        toast: crate::backend::api::ToastNotification,
    ) -> bool {
        if !system_toast_allowed(self.do_not_disturb, toast.urgency) {
            log::debug!("toast {:?} held back by do-not-disturb", toast.title);
            return false;
        }
        backend.compositor_push_toast(toast);
        true
    }

    /// Copy the visible selection without invoking an action or closing its
    /// notification. Search text selected by the user keeps copy priority.
    pub(crate) fn copy_selected_notification(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
    ) {
        if !self.features.system_ui.is_notification_center()
            || self.features.system_ui.is_locked()
            || backend.compositor_session_locked()
            || self
                .state
                .sel_mon
                .is_some_and(|key| self.monitor_key_is_locked(key))
            || self.features.system_ui.notice_clear_pending().is_some()
        {
            return;
        }
        if self.system_ui_dirty {
            self.sync_system_ui(backend);
            return;
        }
        let selected_text = self
            .features
            .system_ui
            .selected_search_text(self.system_ui_query_replace)
            .map(str::to_owned);
        let selecting_text = selected_text.is_some();
        let Some(text) = selected_text.or_else(|| {
            self.features
                .system_ui
                .notification_copy_text(&self.features.notifications)
        }) else {
            return;
        };
        let success = backend.set_clipboard_text(&text);
        if success {
            self.record_clipboard(&text);
        }
        self.features
            .system_ui
            .set_notification_message(match (success, selecting_text) {
                (true, true) => "Search text copied",
                (true, false) => "Notification copied",
                (false, _) => "Could not copy text",
            });
        self.sync_system_ui(backend);
    }

    /// Drop one notification from the history and tell subscribers why, so the
    /// freedesktop bridge can emit `NotificationClosed` with the same reason.
    pub(crate) fn close_notification(&mut self, id: u32, reason: CloseReason) -> bool {
        if !self.features.notifications.close(id) {
            return false;
        }
        if self.features.system_ui.is_notification_center() {
            self.features.system_ui_button_down = None;
        }
        self.features.notifications.save();
        self.broadcast_ipc_event(
            "notification/closed",
            serde_json::json!({ "id": id, "reason": reason.code() }),
        );
        if self.features.system_ui.notifications_grouped()
            || (reason != CloseReason::Dismissed
                && self.features.system_ui.searching_notifications())
        {
            self.refresh_open_notification_center();
        } else {
            self.features.system_ui.remove_notification(id);
        }
        self.refresh_open_control_center();
        self.repaint_open_notification_center();
        true
    }

    /// The caller confirms the exact sender shown by the selected record.
    pub(crate) fn dismiss_notification_group(&mut self, id: u32) -> usize {
        use super::system_ui::{ListKind, RowData, SystemUiState};
        let SystemUiState::ListPanel {
            kind: ListKind::Notifications(_),
            rows,
            selected,
            ..
        } = &self.features.system_ui
        else {
            return 0;
        };
        let Some(RowData::Notification {
            id: shown_id,
            sender: Some(sender),
            ..
        }) = rows.get(*selected).map(|row| &row.data)
        else {
            return 0;
        };
        if *shown_id != id {
            return 0;
        }
        let app = sender.sender_name();
        if !groupable_sender(app)
            || self
                .features
                .notifications
                .get(id)
                .is_none_or(|record| record.app != app)
        {
            return 0;
        }
        let ids: Vec<_> = self
            .features
            .notifications
            .recent()
            .filter(|record| record.app == app)
            .map(|r| r.id)
            .collect();
        if self.features.system_ui.is_notification_center() {
            self.features.system_ui_button_down = None;
        }
        let count = ids.len();
        for id in ids {
            if self.features.notifications.close(id) {
                self.broadcast_ipc_event(
                    "notification/closed",
                    serde_json::json!({ "id": id, "reason": CloseReason::Dismissed.code() }),
                );
            }
        }
        self.features.notifications.save();
        self.refresh_open_notification_center();
        self.refresh_open_control_center();
        count
    }

    /// Drop the whole history, emitting one close event per notification so
    /// senders waiting on `NotificationClosed` are not left hanging.
    pub(crate) fn clear_notifications(&mut self) -> usize {
        if self.features.system_ui.is_notification_center() {
            self.features.system_ui_button_down = None;
        }
        let ids: Vec<u32> = self
            .features
            .notifications
            .recent()
            .map(|record| record.id)
            .collect();
        let count = self.features.notifications.clear();
        self.features.notifications.save();
        for id in ids {
            self.broadcast_ipc_event(
                "notification/closed",
                serde_json::json!({ "id": id, "reason": CloseReason::Undefined.code() }),
            );
        }
        self.features.system_ui.clear_notifications();
        self.refresh_open_control_center();
        self.repaint_open_notification_center();
        count
    }

    /// The open notification center lost rows in memory; the frame tick must
    /// push the new list. The keyboard paths sync the panel themselves, but a
    /// close that arrives over IPC — an application cancelling its own
    /// notification — has no such follow-up, and until something else
    /// repainted, the screen kept the old rows under the old highlight while
    /// Return acted on whatever had slid into the selected slot.
    fn repaint_open_notification_center(&mut self) {
        if self.features.system_ui.is_notification_center() {
            self.mark_system_ui_dirty();
        }
    }

    /// Report an action so the sending application can run it. The
    /// notification is closed the way the specification expects once one of
    /// its actions was invoked.
    ///
    /// Returns false for an identifier that is not in the history or a key
    /// the record never offered: no client may be handed an `ActionInvoked`
    /// for an action it did not register.
    pub(crate) fn invoke_notification_action(&mut self, id: u32, action: &str) -> bool {
        let offered = self
            .features
            .notifications
            .get(id)
            .is_some_and(|record| record.actions.iter().any(|entry| entry.key == action));
        if !offered {
            log::warn!("notification {id} was not offering the action {action:?}");
            return false;
        }
        // `ActionInvoked` before `NotificationClosed`, which is the order the
        // specification expects and the bridge's single event channel keeps.
        self.broadcast_ipc_event(
            "notification/action",
            serde_json::json!({ "id": id, "action": action }),
        );
        self.close_notification(id, CloseReason::Dismissed);
        true
    }

    pub(crate) fn dispatch_notification_action(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
        id: u32,
        key: &str,
    ) -> bool {
        let artifact = self
            .features
            .notifications
            .get(id)
            .and_then(|record| record.recording_artifact.clone());
        let (Some(action), Some(artifact)) = (GifNotificationAction::from_key(key), artifact)
        else {
            return self.invoke_agent_or_notification_action(backend, id, key);
        };
        if self.features.system_ui.is_locked()
            || !self.features.monitor_lock.is_empty()
            || !self.invoke_notification_action(id, key)
        {
            return false;
        }
        self.invoke_gif_notification_action(backend, action, artifact);
        true
    }

    /// Rebuild an open notification center against the live history, keeping
    /// the user's place.
    ///
    /// A notification arriving mid-pick would otherwise reset the selection to
    /// the newest row — moving the cursor from `Later` onto some other row's
    /// `Restart now` between reading it and pressing Return.
    fn refresh_open_notification_center(&mut self) {
        if !self.features.system_ui.is_notification_center() {
            return;
        }
        self.features
            .system_ui
            .refresh_notification_center(&self.features.notifications, now_unix_ms());
        // As with the control center: rebuilt here, pushed by the tick. A
        // notification arriving while the center is open was otherwise
        // invisible until the user pressed a key.
        self.mark_system_ui_dirty();
    }

    /// JSON snapshot of the history for the `get_notifications` query.
    pub(crate) fn notifications_json(&self) -> serde_json::Value {
        let now = now_unix_ms();
        let items: Vec<serde_json::Value> = self
            .features
            .notifications
            .recent()
            .map(|record| {
                serde_json::json!({
                    "id": record.id,
                    "app": record.app,
                    "summary": record.summary,
                    "body": record.body,
                    "urgency": record.urgency,
                    "posted_unix_ms": record.posted_unix_ms,
                    "age": format_age(now, record.posted_unix_ms),
                    "suppressed": record.suppressed,
                    "actions": record.actions.iter().map(|action| serde_json::json!({
                        "key": action.key,
                        "label": action.label,
                    })).collect::<Vec<_>>(),
                    // Derived, and kept so readers written against the old
                    // single-action payload still find the key Return runs.
                    "default_action": record.actions
                        .get(default_action_index(&record.actions))
                        .map(|action| action.key.clone()),
                })
            })
            .collect();
        serde_json::json!({
            "do_not_disturb": self.do_not_disturb,
            "count": items.len(),
            "capacity": MAX_HISTORY,
            "center_open": self.features.system_ui.is_notification_center(),
            "selected_id": self
                .features
                .system_ui
                .selected_notification()
                .map(|(id, _)| id),
            "notifications": items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_path_ignores_empty_and_relative_xdg_and_never_uses_tmp() {
        let home = Path::new("/home/u");
        let expected = PathBuf::from("/home/u/.local/share/jwm").join(HISTORY_FILE);
        for xdg in [None, Some(""), Some("data"), Some("~/.local/share")] {
            assert_eq!(
                history_path_from_dirs(xdg.map(Path::new), Some(home)),
                Some(expected.clone()),
                "{xdg:?}"
            );
        }
        assert_eq!(
            history_path_from_dirs(Some(Path::new("/x")), Some(home)),
            Some(PathBuf::from("/x/jwm").join(HISTORY_FILE))
        );
        assert_eq!(history_path_from_dirs(Some(Path::new("data")), None), None);
        assert_eq!(
            history_path_from_dirs(None, Some(Path::new("relative"))),
            None
        );
    }

    fn request(summary: &str) -> NotificationRequest {
        NotificationRequest {
            app: "test".into(),
            summary: summary.into(),
            body: "body".into(),
            urgency: 1,
            replaces_id: 0,
            actions: Vec::new(),
        }
    }

    #[test]
    fn notification_copy_formats_full_message_without_action_metadata() {
        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                app: "Builder".into(),
                summary: "Café 项目".into(),
                body: "Open <log> to inspect the failure".into(),
                actions: vec![action("private-action-key", "Retry job")],
                ..Default::default()
            },
            1_000,
            false,
        );
        let record = center.get(id).unwrap();
        assert_eq!(
            record.copy_text().as_deref(),
            Some("Builder\nCafé 项目\nOpen <log> to inspect the failure")
        );
        for (app, summary, body, expected) in [
            ("", "", "Body only", Some("Body only")),
            ("Mail", "Ready", "", Some("Mail\nReady")),
            ("", "", "", None),
        ] {
            let id = center.push(
                &NotificationRequest {
                    app: app.into(),
                    summary: summary.into(),
                    body: body.into(),
                    ..Default::default()
                },
                1_000,
                false,
            );
            assert_eq!(center.get(id).unwrap().copy_text().as_deref(), expected);
        }
        let id = center.push(
            &NotificationRequest {
                body: "界".repeat(MAX_TEXT_CHARS + 30),
                ..Default::default()
            },
            1_000,
            false,
        );
        assert_eq!(
            center.get(id).unwrap().copy_text(),
            Some(format!("{}…", "界".repeat(MAX_TEXT_CHARS - 1)))
        );
    }

    fn action(key: &str, label: &str) -> NotificationAction {
        NotificationAction {
            key: key.into(),
            label: label.into(),
        }
    }

    #[test]
    fn age_search_compares_whole_seconds_at_both_inclusive_boundaries() {
        use crate::jwm::features::search_terms::lowercase_key;
        let mut center = NotificationCenter::new();
        let id = center.push(&request("Ready"), 1_000, false);
        let row = center.get(id).unwrap();
        let matches = |query: &str, elapsed| {
            NotificationSearch::parse(&lowercase_key(query), 1_000 + elapsed)
                .unwrap()
                .visible_actions(row)
                .is_some()
        };
        assert!(matches("age:0s", 999));
        assert!(matches("AGE:<15M", 899_999));
        assert!(!matches("age:<15m", 900_000));
        assert!(matches("距今：＝１５分钟", 900_999));
        assert!(matches("时间：＞＝１５分 －距今：＞１小时", 900_000));
        assert!(matches("age:1h-2d", 3_600_000));
        assert!(matches("age:1h-2d", 172_800_999));
        assert!(!matches("age:1h-2d", 172_801_000));
        assert!(!matches("-距今：１小时－２天", 172_800_000));
        assert!(matches("age:１．．２Ｈ", 3_600_000));
        assert!(matches("age:1-2h age:≤7200s", 7_200_000));
        assert!(!matches("age:1-2h age:≥2h", 7_199_999));
        assert!(matches("age:>4294967295s", u64::MAX - 1_000));
    }

    #[test]
    fn invalid_ages_and_unreliable_timestamps_never_activate_an_exclusion() {
        for value in [
            "",
            "<",
            "1",
            "m",
            "1w",
            "1.5h",
            "1h-",
            "1h-2",
            "1h..60",
            "2h-90m",
            "1h-2h-3h",
            "<1h-2h",
            "4294967296s",
            "49711d",
            "1h..49711d",
        ] {
            for prefix in ["age:", "-age:", "－距今："] {
                let query = format!("{prefix}{value}");
                assert!(
                    NotificationSearch::parse(&query, 2_000).is_none(),
                    "{query}"
                );
            }
        }
        let mut center = NotificationCenter::new();
        for posted in [0, 2_001, u64::MAX] {
            let id = center.push(&request("age:1h"), posted, false);
            let row = center.get(id).unwrap();
            for query in ["age:<1d", "-age:>1h", "-age:<1h"] {
                assert!(
                    NotificationSearch::parse(query, 2_000)
                        .unwrap()
                        .visible_actions(row)
                        .is_none()
                );
            }
            assert!(
                NotificationSearch::parse(r#""age:1h""#, 2_000)
                    .unwrap()
                    .visible_actions(row)
                    .is_some()
            );
        }
    }

    #[test]
    fn age_refresh_disarms_the_expired_result_until_navigation() {
        use crate::jwm::features::system_ui::{NotificationEdit, SystemUiState};
        let mut center = NotificationCenter::new();
        let mut item = request("Ready");
        item.actions = vec![action("default", "Show"), action("retry-job", "Retry")];
        let old = center.push(&item, 1_000, false);
        let new = center.push(&item, 2_000, false);
        let mut panel = SystemUiState::notification_center(&center, 2_000);
        panel.edit_notification_query(
            &center,
            NotificationEdit::Search("app:test age:<15m action:retry"),
        );
        panel.refresh_notification_center(&center, 900_999);
        panel.move_selection(1);
        assert_eq!(
            panel.selected_notification(),
            Some((old, Some("retry-job".into())))
        );
        panel.refresh_notification_center(&center, 901_000);
        assert_eq!(panel.selected_notification(), None);
        assert_eq!(panel.notification_action_at(0), None);
        panel.refresh_notification_center(&center, 901_500);
        assert_eq!(panel.selected_notification(), None);
        panel.move_selection(1);
        assert_eq!(
            panel.selected_notification(),
            Some((new, Some("retry-job".into())))
        );
        item.replaces_id = new;
        center.push(&item, 902_000, false);
        panel.refresh_notification_center(&center, 902_000);
        assert_eq!(panel.selected_notification_cursor(), Some((new, 0)));
    }

    #[test]
    fn sender_mute_expires_without_a_timer_and_guards_stale_rows() {
        let mut center = NotificationCenter::new();
        let now = 42_000;
        let id = center.push(&request("Ready"), now, false);
        let offered = center.sender_mute(center.get(id).unwrap(), now).unwrap();
        center.toggle_sender_mute(id, &offered, now).unwrap();
        let resume = center.sender_mute(center.get(id).unwrap(), now).unwrap();
        let end = now + SENDER_MUTE_MS;
        assert_eq!(resume.until_ms, Some(end));
        assert_eq!(center.muted_until("test", now - 1), None);
        assert_eq!(center.muted_until("test", end - 1), Some(end));
        let earlier = center.push(&request("Earlier"), end - 1, false);
        let later = center.push(&request("Later"), end, false);
        assert!(center.get(earlier).unwrap().suppressed);
        assert!(!center.get(later).unwrap().suppressed);
        let rolled_back = center.push(&request("Clock rolled back"), end - 5_000, false);
        assert!(!center.get(rolled_back).unwrap().suppressed);
        center.toggle_sender_mute(id, &resume, end).unwrap();
        assert_eq!(center.muted_until("test", end), None);
        center.push(
            &NotificationRequest {
                app: "Other".into(),
                replaces_id: id,
                ..request("Replaced")
            },
            end,
            false,
        );
        center.toggle_sender_mute(id, &offered, end).unwrap();
        assert!(center.muted_senders.is_empty());
    }

    #[test]
    fn sender_mutes_are_session_only_bounded_and_exclude_ambiguous_names() {
        let mut center = NotificationCenter::new();
        for app in [String::new(), " ".into(), "長".repeat(MAX_TEXT_CHARS + 1)] {
            let id = center.push(
                &NotificationRequest {
                    app,
                    ..request("A")
                },
                1,
                false,
            );
            assert!(center.sender_mute(center.get(id).unwrap(), 1).is_none());
        }
        for i in 0..=MAX_HISTORY {
            let id = center.push(
                &NotificationRequest {
                    app: format!("App {i}"),
                    ..request("B")
                },
                1,
                false,
            );
            let offered = center.sender_mute(center.get(id).unwrap(), 1).unwrap();
            assert_eq!(
                center.toggle_sender_mute(id, &offered, 1).is_ok(),
                i < MAX_HISTORY
            );
        }
        assert_eq!(center.muted_senders.len(), MAX_HISTORY);
        assert_eq!(center.muted_until("App 0", 2), Some(1 + SENDER_MUTE_MS));
        let saved = serialize_history(&center.records, center.next_id);
        assert!(parse_history(&saved).unwrap().muted_senders.is_empty());
        let next = center.push(&request("Next"), 1 + SENDER_MUTE_MS, false);
        let offered = center
            .sender_mute(center.get(next).unwrap(), 1 + SENDER_MUTE_MS)
            .unwrap();
        center
            .toggle_sender_mute(next, &offered, 1 + SENDER_MUTE_MS)
            .unwrap();
        assert_eq!(center.muted_senders.len(), 1);
    }

    #[test]
    fn a_flat_list_pairs_up_in_the_order_it_was_sent() {
        let args = serde_json::json!({
            "actions": ["open", "Open folder", "later", "Later"]
        });
        assert_eq!(
            parse_action_args(&args),
            [action("open", "Open folder"), action("later", "Later")]
        );
    }

    #[test]
    fn a_trailing_key_without_a_label_is_still_invokable() {
        let args = serde_json::json!({ "actions": ["open"] });
        assert_eq!(parse_action_args(&args), [action("open", "")]);
        // …and the center gives it the key as its own label, so the chip is
        // something the user can aim at.
        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                actions: parse_action_args(&args),
                ..request("a")
            },
            1_000,
            false,
        );
        assert_eq!(
            center.get(id).expect("record").actions,
            [action("open", "open")]
        );
    }

    #[test]
    fn an_older_bridge_that_sends_only_a_default_action_still_works() {
        // The bridge is installed separately from the compositor, so a
        // mismatched pair is normal and must keep working in both directions.
        let legacy = serde_json::json!({ "default_action": "open" });
        assert_eq!(parse_action_args(&legacy), [action("open", "")]);
        // With both, the list wins and the legacy field is ignored rather
        // than appended.
        let both = serde_json::json!({
            "actions": ["reply", "Reply"],
            "default_action": "open"
        });
        assert_eq!(parse_action_args(&both), [action("reply", "Reply")]);
        assert_eq!(parse_action_args(&serde_json::json!({})), []);
    }

    #[test]
    fn an_explicit_action_list_never_revives_a_legacy_button() {
        for actions in [
            serde_json::json!([]),
            serde_json::Value::Null,
            serde_json::json!("bad"),
        ] {
            let request = serde_json::json!({
                "actions": actions,
                "default_action": "cancel"
            });
            assert!(parse_action_args(&request).is_empty());
        }
        let oversized = serde_json::json!({
            "default_action": "x".repeat(MAX_ACTION_KEY_CHARS + 1)
        });
        assert!(parse_action_args(&oversized).is_empty());
    }

    #[test]
    fn an_action_refresh_preserves_opaque_keys_and_duplicate_labels() {
        let original = [
            action(" open ", "Open folder"),
            action("open", "Open file"),
            action("open", "Open tab"),
            action("open", "Open tab"),
        ];
        for cursor in 0..original.len() {
            assert_eq!(refreshed_action_index(&original, cursor, &original), cursor);
        }
        let reordered = [
            action("open", "Open tab"),
            action(" open ", "Renamed"),
            action("open", "Open file"),
        ];
        assert_eq!(refreshed_action_index(&original, 0, &reordered), 1);
        assert_eq!(refreshed_action_index(&original, 2, &reordered), 0);
    }

    #[test]
    fn flat_action_parsing_is_bounded_and_rescues_default() {
        let mut flat = Vec::new();
        for index in 0..MAX_ACTIONS + 3 {
            flat.push(serde_json::Value::String(format!("k{index}")));
            flat.push(serde_json::Value::String(format!("Label {index}")));
        }
        flat.push(serde_json::Value::String("default".into()));
        flat.push(serde_json::Value::String("Activate".into()));

        let parsed = parse_action_args(&serde_json::json!({ "actions": flat }));
        assert_eq!(parsed.len(), MAX_ACTIONS);
        assert_eq!(parsed[MAX_ACTIONS - 1], action("default", "Activate"));
    }

    #[test]
    fn opaque_action_keys_survive_parsing_and_history_without_aliases() {
        let args = serde_json::json!({
            "actions": [" open ", "Padded", "open", "Plain", " default ", "Padded default", "default", "Activate", " \t ", "Blank"]
        });
        let parsed = parse_action_args(&args);
        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                actions: parsed,
                ..request("keys")
            },
            1_000,
            false,
        );
        let kept = &center.get(id).unwrap().actions;
        assert_eq!(
            kept.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(),
            [" open ", "open", " default ", "default"]
        );
        assert_eq!(default_action_index(kept), 3);
    }

    #[test]
    fn only_literal_default_is_rescued_and_raw_key_length_is_bounded() {
        let mut offered: Vec<_> = (0..MAX_ACTIONS)
            .map(|i| action(&format!("k{i}"), "Label"))
            .collect();
        offered.push(action(" default ", "Not reserved"));
        assert_eq!(sanitize_actions(&offered), offered[..MAX_ACTIONS]);
        let flat: Vec<_> = offered
            .iter()
            .flat_map(|a| [serde_json::json!(a.key), serde_json::json!(a.label)])
            .collect();
        assert_eq!(parse_flat_actions(&flat), offered[..MAX_ACTIONS]);
        let oversized = format!(" {} ", "k".repeat(MAX_ACTION_KEY_CHARS - 1));
        assert!(!action_key_is_usable(&oversized));
        assert!(sanitize_actions(&[action(&oversized, "Too long")]).is_empty());
        assert!(
            parse_action_args(&serde_json::json!({"actions": [oversized, "Too long"]})).is_empty()
        );
    }

    #[test]
    fn an_action_with_no_key_is_dropped_and_duplicates_are_kept() {
        let kept = sanitize_actions(&[
            action("", "Nowhere"),
            action("open", "Open"),
            action("open", "Open again"),
        ]);
        // An empty key would send the sender back an empty string. A repeated
        // key is kept twice: dropping one would slide every later label onto
        // the wrong chip.
        assert_eq!(kept, [action("open", "Open"), action("open", "Open again")]);
    }

    #[test]
    fn a_label_cannot_break_the_strip_onto_a_second_line() {
        let kept = sanitize_actions(&[action("k", "one\ntwo"), action("l", &"x".repeat(60))]);
        assert!(!kept[0].label.contains('\n'));
        assert!(kept[1].label.chars().count() <= MAX_LABEL_CHARS);
    }

    #[test]
    fn the_reserved_key_survives_the_cap_and_starts_under_the_cursor() {
        let many: Vec<NotificationAction> = (0..MAX_ACTIONS + 2)
            .map(|index| action(&format!("k{index}"), &format!("Label {index}")))
            .collect();
        let mut with_default = many.clone();
        with_default[MAX_ACTIONS + 1] = action("default", "Activate");

        let kept = sanitize_actions(&with_default);
        assert_eq!(kept.len(), MAX_ACTIONS);
        assert!(
            kept.iter().any(|entry| entry.key == "default"),
            "the key Return runs was truncated away"
        );
        // The cursor starts on it wherever it ended up.
        assert_eq!(kept[default_action_index(&kept)].key, "default");

        // No reserved key: the cursor starts on the first action, which is
        // the one deliberate behaviour change — safe because the strip shows
        // which one is selected.
        assert_eq!(default_action_index(&sanitize_actions(&many)), 0);
        assert_eq!(default_action_index(&[]), 0);
    }

    #[test]
    fn action_sanitation_stops_after_rescuing_default() {
        let mut offered: Vec<NotificationAction> = (0..MAX_ACTIONS)
            .map(|index| action(&format!("k{index}"), &format!("Label {index}")))
            .collect();
        offered.push(action("default", "Activate"));

        let source = offered
            .iter()
            .chain(std::iter::once_with(|| -> &NotificationAction {
                panic!("actions were consumed after the final result was fixed")
            }));
        let kept = sanitize_action_iter(source);
        assert_eq!(kept.len(), MAX_ACTIONS);
        assert_eq!(kept[MAX_ACTIONS - 1], action("default", "Activate"));
    }

    #[test]
    fn blank_action_labels_use_a_sanitized_bounded_copy_of_the_key() {
        let key = format!("  open\n{}  ", "界".repeat(MAX_LABEL_CHARS + 8));
        let kept = sanitize_actions(&[action(&key, " \n ")]);

        assert_eq!(kept[0].key, key);
        assert_eq!(kept[0].label.chars().count(), MAX_LABEL_CHARS);
        assert!(kept[0].label.ends_with('\u{2026}'));
        assert!(!kept[0].label.chars().any(char::is_control));
    }

    #[test]
    fn the_rescued_key_is_the_sanitized_one_even_after_an_entry_was_dropped() {
        // Two traps in one input: an unkeyed action ahead of the rest, which
        // shifts the filtered list out of step with the sender's, and a
        // `default` whose label is both too long and multi-line. Rescuing by
        // the sender's index would promote the wrong action *and* put an
        // uncapped, two-line label on a one-line strip.
        let mut offered = vec![action("", "dropped")];
        offered.extend(
            (0..MAX_ACTIONS + 1)
                .map(|index| action(&format!("k{index}"), &format!("Label {index}"))),
        );
        offered.push(action("default", &format!("Restart\n{}", "x".repeat(60))));

        let kept = sanitize_actions(&offered);
        assert_eq!(kept.len(), MAX_ACTIONS);
        let rescued = &kept[MAX_ACTIONS - 1];
        assert_eq!(rescued.key, "default", "the wrong action was promoted");
        assert!(rescued.label.chars().count() <= MAX_LABEL_CHARS);
        assert!(
            !rescued.label.contains('\n'),
            "a two-line label reached the strip"
        );
        assert_eq!(kept[default_action_index(&kept)].key, "default");
        // Nothing was duplicated into the freed slot.
        assert_eq!(kept[MAX_ACTIONS - 2].key, "k4");
    }

    #[test]
    fn a_row_with_buttons_says_so_before_it_is_selected() {
        let mut center = NotificationCenter::new();
        let plain = center.push(&request("plain"), 1_000, false);
        let with = center.push(
            &NotificationRequest {
                actions: vec![action("open", "Open")],
                ..request("offered")
            },
            1_000,
            false,
        );
        let marker = '\u{f0a9}';
        let row = |id| panel_row(center.get(id).expect("record"), 1_000);
        assert!(!row(plain).contains(marker));
        assert!(row(with).contains(marker));
        // The age stays last, which the panel's column alignment depends on.
        assert!(row(with).ends_with("now"));
    }

    #[test]
    fn the_strip_numbers_the_chips_and_marks_the_one_in_use() {
        let strip = action_strip(&[action("a", "Reply"), action("b", "Later")], 1);
        assert!(strip.contains("1 Reply") && strip.contains("2 Later"));
        assert!(strip.contains("*2 Later"), "cursor not marked: {strip:?}");
        for ch in strip
            .chars()
            .filter(|ch| ('\u{f000}'..'\u{f900}').contains(ch))
        {
            assert!((ch as u32) < 0xf600, "{ch:?} is outside FontAwesome 4");
        }
    }

    #[test]
    fn the_strip_is_its_parts_joined_byte_for_byte() {
        // The pointer resolver measures the parts, so the drawn strip must be
        // exactly their concatenation — and exactly what it always was.
        let actions = [action("a", "Reply"), action("b", "Later")];
        let parts = action_strip_parts(&actions, 1);
        assert_eq!(parts.gutter, "      > ");
        assert_eq!(parts.chips, [" 1 Reply", "*2 Later"]);
        assert_eq!(parts.gap, "   ");
        assert_eq!(action_strip(&actions, 1), "      >  1 Reply   *2 Later");
        assert_eq!(
            action_strip(&actions, 1),
            format!("{}{}", parts.gutter, parts.chips.join(parts.gap))
        );
        // No actions: the gutter alone, as before the split into parts.
        assert_eq!(action_strip(&[], 0), "      > ");
    }

    #[test]
    fn replacing_a_notification_replaces_its_buttons_too() {
        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                actions: vec![action("cancel", "Cancel")],
                ..request("copying")
            },
            1_000,
            false,
        );
        // The copy finished; there is nothing left to cancel.
        center.push(
            &NotificationRequest {
                replaces_id: id,
                actions: Vec::new(),
                ..request("copied")
            },
            2_000,
            false,
        );
        assert!(center.get(id).expect("record").actions.is_empty());
    }

    #[test]
    fn identifiers_start_at_one_and_increase() {
        let mut center = NotificationCenter::new();
        assert_eq!(center.push(&request("a"), 1_000, false), 1);
        assert_eq!(center.push(&request("b"), 2_000, false), 2);
    }

    #[test]
    fn identifier_wrap_skips_zero() {
        let mut center = NotificationCenter::new();
        center.next_id = u32::MAX;
        assert_eq!(center.allocate_id(), 1);
    }

    #[test]
    fn restored_identifier_wrap_preserves_existing_records() {
        let mut original = NotificationCenter::new();
        for index in 0..MAX_HISTORY {
            original.push(&request(&format!("old{index}")), 1_000, false);
        }
        let mut center = parse_history(&serialize_history(&original.records, u32::MAX)).unwrap();
        let id = center.push(&request("new"), 2_000, false);
        assert_eq!(id, MAX_HISTORY as u32 + 1);
        assert_eq!(center.get(id).unwrap().summary, "new");
        assert_eq!(center.get(2).unwrap().summary, "old1");
        let mut replacement = request("updated");
        replacement.replaces_id = id;
        assert_eq!(center.push(&replacement, 3_000, false), id);
        assert_eq!(center.get(id).unwrap().summary, "updated");
        assert_eq!(center.len(), MAX_HISTORY);
    }

    #[test]
    fn replaces_in_place_without_growing_history() {
        let mut center = NotificationCenter::new();
        let first = center.push(&request("copying 1%"), 1_000, false);
        let mut update = request("copying 90%");
        update.replaces_id = first;
        let second = center.push(&update, 2_000, false);

        assert_eq!(first, second);
        assert_eq!(center.len(), 1);
        let record = center.get(first).expect("record kept");
        assert_eq!(record.summary, "copying 90%");
        assert_eq!(record.posted_unix_ms, 2_000);
    }

    #[test]
    fn replacing_an_unknown_id_appends_a_new_record() {
        let mut center = NotificationCenter::new();
        let mut orphan = request("late update");
        orphan.replaces_id = 4242;
        let id = center.push(&orphan, 1_000, false);

        assert_ne!(id, 4242);
        assert_eq!(center.len(), 1);
    }

    #[test]
    fn history_is_bounded_and_evicts_oldest_first() {
        let mut center = NotificationCenter::new();
        for index in 0..(MAX_HISTORY + 8) {
            center.push(&request(&format!("n{index}")), index as u64, false);
        }
        assert_eq!(center.len(), MAX_HISTORY);
        let newest = center.recent().next().expect("records present");
        assert_eq!(newest.summary, format!("n{}", MAX_HISTORY + 7));
        let oldest = center.recent().last().expect("records present");
        assert_eq!(oldest.summary, "n8");
    }

    #[test]
    fn close_removes_only_the_named_record() {
        let mut center = NotificationCenter::new();
        let first = center.push(&request("a"), 1_000, false);
        let second = center.push(&request("b"), 2_000, false);

        assert!(center.close(first));
        assert!(!center.close(first));
        assert_eq!(center.len(), 1);
        assert!(center.get(second).is_some());
    }

    #[test]
    fn clear_reports_how_many_were_dropped() {
        let mut center = NotificationCenter::new();
        center.push(&request("a"), 1_000, false);
        center.push(&request("b"), 2_000, false);
        assert_eq!(center.clear(), 2);
        assert!(center.is_empty());
        assert_eq!(center.clear(), 0);
    }

    #[test]
    fn recent_lists_newest_first() {
        let mut center = NotificationCenter::new();
        center.push(&request("old"), 1_000, false);
        center.push(&request("new"), 2_000, false);
        let summaries: Vec<_> = center.recent().map(|r| r.summary.clone()).collect();
        assert_eq!(summaries, vec!["new", "old"]);
    }

    #[test]
    fn control_characters_and_overlong_text_are_sanitized() {
        let mut center = NotificationCenter::new();
        let mut noisy = request("line\nbreak");
        noisy.body = "x".repeat(MAX_TEXT_CHARS + 20);
        let id = center.push(&noisy, 1_000, false);
        let record = center.get(id).expect("record kept");

        assert_eq!(record.summary, "line break");
        assert_eq!(record.body.chars().count(), MAX_TEXT_CHARS);
        assert!(record.body.ends_with('\u{2026}'));
    }

    #[test]
    fn sanitation_preserves_unicode_boundaries_control_mapping_and_trim() {
        let exact = "界".repeat(MAX_TEXT_CHARS);
        assert_eq!(sanitize(&exact), exact);

        let over = sanitize(&"界".repeat(MAX_TEXT_CHARS + 1));
        assert_eq!(over.chars().count(), MAX_TEXT_CHARS);
        assert!(over.ends_with('\u{2026}'));
        assert_eq!(sanitize("\u{2003}\nalpha\0beta\t \u{2003}"), "alpha beta");
    }

    #[test]
    fn sanitation_stops_consuming_after_the_ellipsis_is_decided() {
        for limit in [MAX_TEXT_CHARS, MAX_LABEL_CHARS] {
            let source = std::iter::repeat('x')
                .take(limit + 1)
                .chain(std::iter::once_with(|| {
                    panic!("sanitation consumed input after truncation was decided")
                }));
            let shortened = sanitize_chars(source, limit);
            assert_eq!(shortened.chars().count(), limit);
            assert!(shortened.ends_with('\u{2026}'));
        }
    }

    #[test]
    fn urgency_is_clamped_to_the_toast_scale() {
        let mut center = NotificationCenter::new();
        let mut shouty = request("a");
        shouty.urgency = 9;
        let id = center.push(&shouty, 1_000, false);
        assert_eq!(center.get(id).expect("record kept").urgency, 2);
    }

    #[test]
    fn age_labels_step_through_the_units() {
        assert_eq!(format_age(10_000, 10_000), "now");
        assert_eq!(format_age(59_000, 0), "now");
        assert_eq!(format_age(60_000, 0), "1m");
        assert_eq!(format_age(3_600_000, 0), "1h");
        assert_eq!(format_age(86_400_000, 0), "1d");
    }

    #[test]
    fn a_backwards_clock_reads_as_now() {
        assert_eq!(format_age(1_000, 9_000), "now");
    }

    #[test]
    fn panel_row_carries_app_summary_body_and_age() {
        let mut center = NotificationCenter::new();
        let id = center.push(&request("Build finished"), 0, false);
        let row = panel_row(center.get(id).expect("record kept"), 120_000);

        assert!(row.contains("[test]"));
        assert!(row.contains("Build finished"));
        assert!(row.contains("body"));
        assert!(row.ends_with("2m"));
    }

    #[test]
    fn suppressed_rows_are_marked() {
        let mut center = NotificationCenter::new();
        let id = center.push(&request("missed"), 0, true);
        let row = panel_row(center.get(id).expect("record kept"), 0);
        assert!(row.contains('\u{f1f6}'));
    }

    #[test]
    fn a_summary_only_record_renders_without_a_dash() {
        let mut center = NotificationCenter::new();
        let mut terse = request("only summary");
        terse.body = String::new();
        let id = center.push(&terse, 0, false);
        let row = panel_row(center.get(id).expect("record kept"), 0);
        assert!(!row.contains('\u{2014}'));
    }

    // ---------------------------------------------------------------------
    // Persistence
    // ---------------------------------------------------------------------

    fn history_temp_root(tag: &str) -> std::path::PathBuf {
        let sequence = HISTORY_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "jwm-notification-history-{tag}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn history_duplicate_ids_keep_newest_and_close_once() {
        let mut original = NotificationCenter::new();
        original.push(&request("old"), 1_000, false);
        original.push(&request("other"), 2_000, false);
        original.push(&request("new"), 3_000, false);
        original.records.back_mut().unwrap().id = 1;
        let text = serialize_history(&original.records, original.next_id);
        let mut restored = parse_history(&text).unwrap();
        assert_eq!(restored.len(), 2);
        assert_eq!(restored.get(1).unwrap().summary, "new");
        restored.close(1);
        assert!(restored.get(1).is_none());
        assert!(restored.get(2).is_some());
    }

    #[test]
    fn history_round_trips_through_the_disk_format() {
        let mut center = NotificationCenter::new();
        center.push(
            &NotificationRequest {
                actions: vec![action("default", "Open")],
                ..request("first")
            },
            1_000,
            false,
        );
        center.push(&request("第 二 条"), 2_000, true);

        let text = serialize_history(&center.records, center.next_id);
        let document: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(document["version"], HISTORY_FILE_VERSION);

        let mut restored = parse_history(&text).expect("a v1 file parses");
        assert_eq!(restored.records, center.records);
        assert_eq!(restored.next_id, center.next_id);
        // The identifier counter survives too, so a post-restart notification
        // cannot collide with a restored one.
        assert_eq!(restored.push(&request("after restart"), 3_000, false), 3);
        assert!(restored.get(2).is_some());
    }

    #[test]
    fn history_parse_rejects_corrupt_json_and_foreign_versions() {
        assert!(parse_history("not json").is_none());
        assert!(parse_history("{\"version\":2,\"next_id\":1,\"notifications\":[]}").is_none());
        // A missing version is not implicitly v1.
        assert!(parse_history("{\"next_id\":1,\"notifications\":[]}").is_none());
        // A truncated record is corrupt, not a record with defaults.
        assert!(
            parse_history("{\"version\":1,\"next_id\":1,\"notifications\":[{\"id\":1}]}").is_none()
        );
    }

    #[test]
    fn an_empty_history_round_trips() {
        let text = serialize_history(&Vec::<NotificationRecord>::new(), 7);
        let mut center = parse_history(&text).expect("an empty v1 file parses");
        assert!(center.is_empty());
        assert_eq!(center.push(&request("fresh"), 0, false), 8);
    }

    #[test]
    fn history_parse_keeps_only_the_newest_records() {
        let records: Vec<serde_json::Value> = (1..=(MAX_HISTORY + 5) as u32)
            .map(|id| {
                serde_json::json!({
                    "id": id,
                    "app": "app",
                    "summary": format!("n{id}"),
                    "body": "",
                    "urgency": 1,
                    "posted_unix_ms": u64::from(id),
                    "suppressed": false,
                    "actions": [],
                })
            })
            .collect();
        let text = serde_json::json!({
            "version": HISTORY_FILE_VERSION,
            "next_id": 900,
            "notifications": records,
        })
        .to_string();

        let center = parse_history(&text).expect("well-formed file");
        assert_eq!(center.len(), MAX_HISTORY);
        assert_eq!(
            center.recent().next().expect("newest").id,
            (MAX_HISTORY + 5) as u32
        );
        assert_eq!(center.recent().last().expect("oldest kept").id, 6);
        assert_eq!(center.next_id, 900);
    }

    #[test]
    fn history_serialize_keeps_only_the_newest_records() {
        let many: Vec<NotificationRecord> = (1..=(MAX_HISTORY + 5) as u32)
            .map(|id| NotificationRecord {
                id,
                app: "app".into(),
                summary: format!("n{id}"),
                body: String::new(),
                urgency: 1,
                posted_unix_ms: u64::from(id),
                suppressed: false,
                actions: Vec::new(),
                recording_artifact: None,
            })
            .collect();

        let text = serialize_history(&many, 42);
        let document: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        let written = document["notifications"].as_array().expect("array");
        assert_eq!(written.len(), MAX_HISTORY);
        assert_eq!(written[0]["id"], 6);
        assert_eq!(document["next_id"], 42);
    }

    #[test]
    fn history_parse_rechecks_posting_time_bounds() {
        let text = serde_json::json!({
            "version": HISTORY_FILE_VERSION,
            "next_id": 3,
            "notifications": [
                {
                    "id": 0,
                    "app": "app",
                    "summary": "zero",
                    "body": "",
                    "urgency": 1,
                    "posted_unix_ms": 1,
                    "suppressed": false,
                    "actions": [],
                },
                {
                    "id": 9,
                    "app": "app",
                    "summary": format!("loud\n{}", "x".repeat(MAX_TEXT_CHARS + 20)),
                    "body": "",
                    "urgency": 9,
                    "posted_unix_ms": 2,
                    "suppressed": false,
                    "actions": [{"key": "  ", "label": "dropped"}],
                },
            ],
        })
        .to_string();

        let mut center = parse_history(&text).expect("well-formed file");
        assert_eq!(center.len(), 1, "the zero identifier is reserved");
        let record = center.get(9).expect("record kept");
        assert_eq!(record.urgency, 2);
        assert_eq!(record.summary.chars().count(), MAX_TEXT_CHARS);
        assert!(!record.summary.chars().any(char::is_control));
        assert!(record.actions.is_empty(), "a keyless action is dropped");
        // The file's counter lagged its own records; allocation must stay
        // ahead of every restored identifier.
        assert_eq!(center.push(&request("fresh"), 0, false), 10);
    }

    #[test]
    fn history_load_rejects_oversized_files_and_special_sources() {
        use std::os::unix::ffi::OsStrExt as _;

        let root = history_temp_root("load");

        let oversized = root.join("oversized");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_HISTORY_BYTES + 1)
            .unwrap();
        assert!(NotificationCenter::load_from_path(&oversized).is_empty());

        let fifo = root.join("fifo");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
        // Opening a FIFO for a normal blocking read would hang here until a
        // writer appeared. The loader must reject it immediately instead.
        assert!(NotificationCenter::load_from_path(&fifo).is_empty());

        // A missing file is the normal first-run case: just an empty history.
        assert!(NotificationCenter::load_from_path(&root.join("absent")).is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_damaged_history_file_loads_as_empty() {
        let root = history_temp_root("damaged");
        let path = root.join(HISTORY_FILE);
        fs::write(
            &path,
            "{\"version\":1,\"next_id\":1,\"notifications\":[{\"id\":",
        )
        .unwrap();
        assert!(NotificationCenter::load_from_path(&path).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_write_supports_a_bare_relative_filename() {
        struct RemoveFile(std::path::PathBuf);
        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let sequence = HISTORY_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::path::PathBuf::from(format!(
            ".jwm-history-relative-test-{}-{sequence}",
            std::process::id()
        ));
        // Claim a unique filename without changing the process working directory.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _cleanup = RemoveFile(path.clone());
        drop(file);
        atomic_write_history(&path, b"relative history").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"relative history");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn failed_history_publish_preserves_destination_and_removes_owned_temporary() {
        let root = history_temp_root("failed-publish");
        let path = root.join(HISTORY_FILE);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("marker"), b"unchanged").unwrap();
        assert!(atomic_write_history_with_sequence(&path, b"replacement", || 0).is_err());
        assert_eq!(fs::read(path.join("marker")).unwrap(), b"unchanged");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_write_retries_collisions_without_removing_another_writers_file() {
        let root = history_temp_root("collision");
        let path = root.join(HISTORY_FILE);
        fs::write(&path, b"old").unwrap();
        let occupied = root.join(format!(".{HISTORY_FILE}.tmp-{}-0", std::process::id()));
        fs::write(&occupied, b"other writer").unwrap();
        let mut sequence = 0;
        atomic_write_history_with_sequence(&path, b"new", || {
            let value = sequence;
            sequence += 1;
            value
        })
        .unwrap();
        assert_eq!(sequence, 2);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let mut attempts = 0;
        let error = atomic_write_history_with_sequence(&path, b"lost", || {
            attempts += 1;
            0
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(attempts, 128);
        assert_eq!(fs::read(&occupied).unwrap(), b"other writer");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_save_replaces_a_symlink_without_touching_its_target() {
        let root = history_temp_root("write");
        let victim = root.join("victim");
        fs::write(&victim, "unchanged").unwrap();
        let path = root.join(HISTORY_FILE);
        std::os::unix::fs::symlink(&victim, &path).unwrap();

        let mut center = NotificationCenter::new();
        center.push(&request("kept across restarts"), 1_000, false);
        atomic_write_history(
            &path,
            serialize_history(&center.records, center.next_id).as_bytes(),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "unchanged");
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let restored = NotificationCenter::load_from_path(&path);
        assert_eq!(restored.records, center.records);
        assert_eq!(restored.next_id, center.next_id);
        fs::remove_dir_all(root).unwrap();
    }

    /// Regression: `load()` read and wrote the user's real history file in
    /// test builds too, so a test posting through a production-built `Jwm`
    /// wrote the developer's notification history. A test build's center has
    /// no path, so `save` is a no-op that starts no writer, while the
    /// configuration's Do-Not-Disturb seed is still taken.
    #[test]
    fn a_test_build_loads_an_in_memory_center_that_keeps_the_dnd_seed() {
        let mut center = NotificationCenter::load();
        assert!(center.path.is_none());
        assert_eq!(
            center.config_do_not_disturb,
            Some(crate::config::CONFIG.load().behavior().do_not_disturb)
        );

        center.push(&request("kept in memory"), 1, false);
        center.save();
        assert!(
            center.writer.is_none(),
            "an in-memory center spawns no writer"
        );
        assert_eq!(center.recent().count(), 1);
    }

    #[test]
    fn saves_are_coalesced_off_the_posting_path_and_flushed_at_the_end() {
        let root = history_temp_root("writer");
        let path = root.join(HISTORY_FILE);
        let mut center = NotificationCenter::load_from_path(&path);
        for index in 0..10 {
            center.push(&request(&format!("n{index}")), index, false);
            center.save();
        }
        // The posting path only copied the records. The thread writes at
        // most once per window, and finishing lands the newest snapshot
        // before returning.
        let written = center
            .writer
            .take()
            .expect("the first save starts the writer")
            .finish();
        assert!(
            (1..10).contains(&written),
            "ten saves inside one window wrote {written} times"
        );
        let restored = NotificationCenter::load_from_path(&path);
        assert_eq!(restored.records, center.records);
        assert_eq!(restored.next_id, center.next_id);
        fs::remove_dir_all(root).unwrap();
    }

    /// The regression: on an unbounded channel, every save made while the
    /// writer sat in a stalled fsync queued another full copy of the
    /// history. The slot keeps one — the newest — and that is all the writer
    /// writes once the disk comes back.
    #[test]
    fn a_stalled_write_holds_one_pending_snapshot_not_a_backlog() {
        let slot = Arc::new(HistorySlot::default());
        let writes = Arc::new(AtomicU64::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<u32>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let writer = {
            let slot = Arc::clone(&slot);
            let writes = Arc::clone(&writes);
            thread::spawn(move || {
                write_history_snapshots(
                    &slot,
                    Duration::ZERO,
                    |snapshot| {
                        let _ = entered_tx.send(snapshot.next_id);
                        // Every write stalls until the test lets it go, the
                        // way an fsync on a wedged disk does.
                        let _ = release_rx.recv();
                        true
                    },
                    &writes,
                );
            })
        };
        let snapshot = |next_id: u32| HistorySnapshot {
            records: Vec::new(),
            next_id,
        };

        assert!(slot.put(snapshot(0)).is_ok());
        assert_eq!(entered_rx.recv().ok(), Some(0), "the writer is mid-write");
        // A notification flood during the stall.
        for next_id in 1..=1000 {
            assert!(slot.put(snapshot(next_id)).is_ok());
            assert_eq!(slot.waiting(), 1, "only the newest snapshot waits");
        }

        release_tx.send(()).expect("release the stalled write");
        assert_eq!(
            entered_rx.recv().ok(),
            Some(1000),
            "the next write is the newest snapshot, not the next in a queue"
        );
        release_tx.send(()).expect("release the second write");
        slot.close();
        writer
            .join()
            .expect("the writer exits once closed and drained");
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        assert!(entered_rx.try_recv().is_err(), "nothing else was written");
        assert_eq!(slot.waiting(), 0);
    }

    /// A writer thread that died must refuse the hand-off, so `save` writes
    /// inline instead of parking the change where nobody will take it.
    #[test]
    fn a_dead_writer_refuses_the_snapshot() {
        let slot = Arc::new(HistorySlot::default());
        let writes = AtomicU64::new(0);
        assert!(
            slot.put(HistorySnapshot {
                records: Vec::new(),
                next_id: 1,
            })
            .is_ok()
        );
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write_history_snapshots(
                &slot,
                Duration::ZERO,
                |_| panic!("the writer died mid-write"),
                &writes,
            );
        }));
        assert!(died.is_err());
        let refused = slot.put(HistorySnapshot {
            records: Vec::new(),
            next_id: 2,
        });
        assert_eq!(refused.err().map(|snapshot| snapshot.next_id), Some(2));
    }

    #[test]
    fn an_in_memory_center_persists_nothing() {
        let mut center = NotificationCenter::new();
        center.push(&request("unsaved"), 0, false);
        center.save();
        assert!(center.writer.is_none());
        assert!(center.path.is_none());
    }

    #[test]
    fn an_over_long_key_is_dropped_rather_than_truncated() {
        let long = "k".repeat(MAX_ACTION_KEY_CHARS + 1);
        let exact = "k".repeat(MAX_ACTION_KEY_CHARS);
        let kept = sanitize_actions(&[action(&long, "Too long"), action(&exact, "Fits")]);
        assert_eq!(kept, [action(&exact, "Fits")]);
        // The flat decoder applies the same rule, so the two count the same
        // entries against the cap.
        let parsed = parse_action_args(&serde_json::json!({
            "actions": [long, "Too long", exact, "Fits"]
        }));
        assert_eq!(parsed, [action(&exact, "Fits")]);
    }

    #[test]
    fn history_written_by_this_version_always_loads() {
        // The widest record the sanitizers let through: four-byte characters
        // wherever text is allowed, and keys of a control character, which
        // JSON escapes to six bytes apiece.
        let text = "\u{1F600}".repeat(MAX_TEXT_CHARS);
        let label = "\u{1F600}".repeat(MAX_LABEL_CHARS);
        let key = "\u{1}".repeat(MAX_ACTION_KEY_CHARS);
        let mut center = NotificationCenter::new();
        center.next_id = u32::MAX - MAX_HISTORY as u32 - 1;
        for _ in 0..MAX_HISTORY {
            center.push(
                &NotificationRequest {
                    app: text.clone(),
                    summary: text.clone(),
                    body: text.clone(),
                    urgency: 2,
                    replaces_id: 0,
                    actions: (0..MAX_ACTIONS).map(|_| action(&key, &label)).collect(),
                },
                u64::MAX,
                true,
            );
        }
        let record = center.recent().next().expect("records present");
        assert_eq!(record.actions.len(), MAX_ACTIONS);
        assert_eq!(record.actions[0].key, key, "the widest key must survive");
        let record_bytes = serde_json::to_string(record).expect("serializable").len() as u64;
        assert!(
            record_bytes <= MAX_HISTORY_RECORD_BYTES,
            "a record can reach {record_bytes} bytes, over the {MAX_HISTORY_RECORD_BYTES} budget"
        );

        let serialized = serialize_history(&center.records, center.next_id);
        assert!(
            serialized.len() as u64 <= MAX_HISTORY_BYTES,
            "a full history can reach {} bytes, over the {MAX_HISTORY_BYTES} limit",
            serialized.len()
        );
        let restored = parse_history(&serialized).expect("a v1 file parses");
        assert_eq!(restored.records, center.records);
    }

    #[test]
    fn eviction_reports_the_identifiers_that_still_owe_a_close() {
        let mut center = NotificationCenter::new();
        let first = center.push(&request("first"), 0, false);
        for index in 0..MAX_HISTORY {
            center.push(&request(&format!("n{index}")), index as u64, false);
        }
        assert_eq!(center.take_evicted(), vec![first]);
        assert!(center.take_evicted().is_empty(), "reported once");
        assert!(center.get(first).is_none());
    }

    #[test]
    fn the_posted_event_carries_the_record_not_the_request() {
        let mut center = NotificationCenter::new();
        let mut huge = request("big");
        huge.body = "x".repeat(200 * 1024);
        let id = center.push(&huge, 1_000, true);
        let payload = posted_event_payload(center.get(id).expect("record"));
        assert_eq!(payload["id"], id);
        assert_eq!(
            payload["body"].as_str().expect("body").chars().count(),
            MAX_TEXT_CHARS
        );
        assert_eq!(payload["suppressed"], true);
    }

    #[test]
    fn a_reload_that_did_not_touch_dnd_keeps_the_runtime_toggle() {
        assert!(do_not_disturb_after_config_apply(true, Some(false), false));
        assert!(!do_not_disturb_after_config_apply(false, Some(true), true));
    }

    #[test]
    fn a_configuration_change_to_dnd_wins_over_the_toggle() {
        assert!(do_not_disturb_after_config_apply(false, Some(false), true));
        assert!(!do_not_disturb_after_config_apply(true, Some(true), false));
        // No baseline to compare against: the configuration is adopted.
        assert!(!do_not_disturb_after_config_apply(true, None, false));
    }

    #[test]
    fn reconciling_remembers_the_configuration_it_saw() {
        let mut center = NotificationCenter::new();
        // First sight: the configuration (off) is adopted.
        assert!(!center.reconcile_do_not_disturb(false, false));
        // The user toggles on; a reload that left the setting alone keeps it.
        assert!(center.reconcile_do_not_disturb(true, false));
        // `set_config` turns it on in the configuration: adopted.
        assert!(center.reconcile_do_not_disturb(true, true));
        // The user toggles off again; the next unchanged reload keeps that.
        assert!(!center.reconcile_do_not_disturb(false, true));
    }

    #[test]
    fn system_toasts_respect_dnd_except_critical_ones() {
        assert!(system_toast_allowed(false, 1));
        assert!(!system_toast_allowed(true, 0));
        assert!(!system_toast_allowed(true, 1));
        assert!(system_toast_allowed(true, 2));
    }

    #[test]
    fn the_documented_close_reasons_are_the_codes_senders_receive() {
        // `docs/notifications.md`'s table is the contract a sender reads: the
        // number in a row leaves the process unchanged — the bridge forwards
        // whatever `notification/closed` carries straight into
        // `NotificationClosed`'s reason argument. The table is parsed and
        // driven rather than restated, so this cannot be satisfied by a
        // literal of its own.
        const DOC: &str = include_str!("../../../docs/notifications.md");
        let table = DOC
            .split_once("| Reason | What closed the record |")
            .expect("docs/notifications.md carries the close-reason table")
            .1
            .split_once("\n\n")
            .expect("the table ends at a blank line")
            .0;
        let documented: Vec<(u32, String)> = table
            .lines()
            .filter_map(|line| line.trim().strip_prefix("| `"))
            .filter_map(|row| row.split_once('`'))
            .filter_map(|(code, rest)| {
                let code = code.parse::<u32>().ok()?;
                let name = rest.trim_start().split_whitespace().next()?;
                Some((code, name.to_string()))
            })
            .collect();
        assert_eq!(documented.len(), 4, "one row per reason: {documented:?}");
        for (code, name) in &documented {
            let reason = match name.as_str() {
                "expired" => CloseReason::Expired,
                "dismissed" => CloseReason::Dismissed,
                "requested" => CloseReason::Requested,
                "undefined" => CloseReason::Undefined,
                other => panic!("the table names a close reason the code lacks: {other}"),
            };
            assert_eq!(reason.code(), *code, "documented reason `{name}`");
        }
        // The cap is the backstop that bounds a `notify-send --wait`, so the
        // number the table quotes has to be the live one.
        assert!(
            table.contains(&format!("{MAX_HISTORY}-record cap")),
            "the eviction row must name the live history cap"
        );

        // The action bullet names the key cap; moving the constant without
        // the prose would tell senders a rule jwm does not apply.
        let bullet = DOC
            .split_once("**An action with no key is dropped**")
            .expect("docs/notifications.md carries the action sanitation bullet")
            .1
            .split_once("\n- ")
            .expect("the bullet ends where the next one starts")
            .0;
        assert!(
            bullet.contains(&format!("longer than {MAX_ACTION_KEY_CHARS} characters")),
            "the action bullet must name the live key cap"
        );
    }

    /// A backend built from the shared dummy ops, recording the full toast
    /// each push delivers so the attribution can be asserted.
    struct ToastCaptureBackend {
        window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
        input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
        property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
        output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
        key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
        cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
        color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
        toasts: Vec<crate::backend::api::ToastNotification>,
    }

    impl ToastCaptureBackend {
        fn new() -> Self {
            Self {
                window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
                input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
                property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
                output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
                key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
                cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
                color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
                toasts: Vec::new(),
            }
        }
    }

    impl crate::backend::api::CompositorBenchmark for ToastCaptureBackend {}
    impl crate::backend::api::BackendDiagnostics for ToastCaptureBackend {}
    impl crate::backend::api::CompositorControl for ToastCaptureBackend {}
    impl crate::backend::api::CompositorMedia for ToastCaptureBackend {}
    impl crate::backend::api::CompositorWorkspaceEffects for ToastCaptureBackend {
        fn compositor_push_toast(&mut self, toast: crate::backend::api::ToastNotification) {
            self.toasts.push(toast);
        }
    }
    impl crate::backend::api::CompositorWindowEffects for ToastCaptureBackend {}
    impl crate::backend::api::CompositorAnnotation for ToastCaptureBackend {}
    impl crate::backend::api::DisplayControl for ToastCaptureBackend {}
    impl crate::backend::api::RenderScheduler for ToastCaptureBackend {}

    impl crate::backend::api::Backend for ToastCaptureBackend {
        fn capabilities(&self) -> crate::backend::api::Capabilities {
            crate::backend::api::Capabilities::default()
        }

        fn root_window(&self) -> Option<crate::backend::common_define::WindowId> {
            Some(crate::backend::common_define::WindowId::from_raw(0))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn check_existing_wm(&self) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }

        fn window_ops(&self) -> &dyn crate::backend::api::WindowOps {
            &self.window_ops
        }

        fn input_ops(&self) -> &dyn crate::backend::api::InputOps {
            &self.input_ops
        }

        fn property_ops(&self) -> &dyn crate::backend::api::PropertyOps {
            &self.property_ops
        }

        fn output_ops(&self) -> &dyn crate::backend::api::OutputOps {
            &self.output_ops
        }

        fn key_ops(&self) -> &dyn crate::backend::api::KeyOps {
            &self.key_ops
        }

        fn key_ops_mut(&mut self) -> &mut dyn crate::backend::api::KeyOps {
            &mut self.key_ops
        }

        fn cursor_provider(&mut self) -> &mut dyn crate::backend::api::CursorProvider {
            &mut self.cursor_provider
        }

        fn color_allocator(&mut self) -> &mut dyn crate::backend::api::ColorAllocator {
            &mut self.color_allocator
        }

        fn run(
            &mut self,
            _handler: &mut dyn crate::backend::api::EventHandler,
        ) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }
    }

    #[test]
    fn grouped_history_preserves_sender_identity_and_newest_group_order() {
        let mut center = NotificationCenter::new();
        let mut ids = Vec::new();
        for (i, app) in ["Mail", "Build", "", "Mail", "mail", "Build"]
            .into_iter()
            .enumerate()
        {
            ids.push(center.push(
                &NotificationRequest {
                    app: app.into(),
                    summary: format!("Message {i}"),
                    ..Default::default()
                },
                i as u64,
                false,
            ));
        }
        let groups = |expanded, selected| {
            center
                .grouped_recent(expanded, selected)
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        let collapsed = [ids[5], ids[4], ids[3], ids[2]];
        assert_eq!(groups(None, None), collapsed);
        assert_eq!(groups(Some(u32::MAX), Some(u32::MAX)), collapsed);
        assert_eq!(
            groups(Some(ids[1]), None),
            [ids[5], ids[1], ids[4], ids[3], ids[2]]
        );
        assert_eq!(
            groups(Some(ids[3]), Some(ids[1])),
            [ids[1], ids[4], ids[3], ids[0], ids[2]]
        );
        assert_eq!(
            groups(Some(ids[0]), Some(ids[0])),
            [ids[5], ids[4], ids[3], ids[0], ids[2]]
        );
        assert!(!groupable_sender(""));
        let truncated = format!("{}…", "x".repeat(MAX_TEXT_CHARS - 1));
        assert!(!groupable_sender(&truncated));
        assert!(groupable_sender("Mail…"));
    }

    #[test]
    fn ambiguous_senders_never_collapse_or_collect_each_other() {
        let mut center = NotificationCenter::new();
        let truncated = "x".repeat(MAX_TEXT_CHARS + 1);
        for (i, app) in ["", &truncated, "", &truncated].into_iter().enumerate() {
            center.push(
                &NotificationRequest {
                    app: app.into(),
                    ..Default::default()
                },
                i as u64,
                false,
            );
        }
        let all: Vec<_> = center.recent().collect();
        assert_eq!(center.grouped_recent(None, None), all);
        for record in &all {
            assert_eq!(center.grouped_recent(Some(record.id), Some(record.id)), all);
        }
    }

    #[test]
    fn group_dismissal_validates_selected_sender_and_leaves_other_apps() {
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.notifications = NotificationCenter::new();
        for app in ["Mail", "Build", "Mail"] {
            jwm.features.notifications.push(
                &NotificationRequest {
                    app: app.into(),
                    summary: "Ready".into(),
                    ..Default::default()
                },
                1,
                false,
            );
        }
        jwm.features.system_ui = crate::jwm::features::SystemUiState::notification_center(
            &jwm.features.notifications,
            2,
        );
        let id = jwm.features.system_ui.selected_notification().unwrap().0;
        assert_eq!(jwm.dismiss_notification_group(id + 1), 0);
        assert_eq!(jwm.dismiss_notification_group(id), 2);
        assert_eq!(jwm.features.notifications.len(), 1);
        assert_eq!(
            jwm.features.notifications.recent().next().unwrap().app,
            "Build"
        );
    }

    #[test]
    fn the_toast_attributes_the_notification_to_its_sender() {
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        // An in-memory history: the test must not touch the user's file.
        jwm.features.notifications = NotificationCenter::new();

        let id = jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                app: "dusk builder".into(),
                summary: "Build finished".into(),
                body: "3 warnings".into(),
                urgency: 1,
                ..Default::default()
            },
            0,
        );
        assert_eq!(backend.toasts.len(), 1);
        let toast = &backend.toasts[0];
        assert_eq!(toast.title, "Build finished");
        assert_eq!(toast.app, "dusk builder");
        assert_eq!(toast.notification_id, id);

        // An empty summary still falls back to the app name for the title,
        // exactly as it always has — and the card is attributed too.
        jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                app: "dusk builder".into(),
                summary: "  ".into(),
                ..Default::default()
            },
            0,
        );
        let toast = &backend.toasts[1];
        assert_eq!(toast.title, "dusk builder");
        assert_eq!(toast.app, "dusk builder");

        // A sender that never identified itself leaves the attribution
        // empty: the card draws no sender line for it.
        jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                summary: "Update ready".into(),
                ..Default::default()
            },
            0,
        );
        let toast = &backend.toasts[2];
        assert_eq!(toast.title, "Update ready");
        assert!(toast.app.is_empty());
    }

    #[test]
    fn sender_mute_filters_toasts_but_keeps_history_actions_and_critical_alerts() {
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.notifications = NotificationCenter::new();
        jwm.do_not_disturb = false;
        let id = jwm.post_notification(&mut backend, &request("First"), 0);
        let center = &mut jwm.features.notifications;
        let now = now_unix_ms();
        let shown = center.sender_mute(center.get(id).unwrap(), now).unwrap();
        center.toggle_sender_mute(id, &shown, now).unwrap();
        let mut update = NotificationRequest {
            app: "  test  ".into(),
            replaces_id: id,
            actions: vec![action("open", "Open")],
            ..request("Updated")
        };
        assert_eq!(jwm.post_notification(&mut backend, &update, 0), id);
        assert_eq!(backend.toasts.len(), 1);
        let record = jwm.features.notifications.get(id).unwrap();
        assert_eq!(posted_event_payload(record)["suppressed"], true);
        assert_eq!(record.actions, update.actions);
        assert_eq!(
            jwm.notifications_json()["notifications"][0]["suppressed"],
            true
        );
        update.replaces_id = 0;
        update.urgency = 2;
        jwm.post_notification(&mut backend, &update, 0);
        assert_eq!(backend.toasts.len(), 2);
        update.app = "Other".into();
        update.urgency = 0;
        jwm.post_notification(&mut backend, &update, 0);
        assert_eq!(backend.toasts.len(), 3);
        assert!(jwm.invoke_notification_action(id, "open"));
        assert!(!jwm.do_not_disturb);
    }

    #[test]
    fn notification_quiet_timer_expires_once_and_preserves_history_and_critical_toasts() {
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.notifications = NotificationCenter::new();
        jwm.do_not_disturb = false;
        jwm.start_notification_quiet(&mut backend, 15);
        let timer = jwm.features.notifications.quiet_timer.unwrap();
        assert!(jwm.do_not_disturb);
        assert_eq!(
            jwm.features
                .notifications
                .quiet_wakeup(timer.deadline - Duration::from_secs(51)),
            Some(Duration::from_secs(51))
        );
        let held = jwm.post_notification(&mut backend, &request("Held"), 0);
        assert!(jwm.features.notifications.get(held).unwrap().suppressed);
        let urgent = NotificationRequest {
            urgency: 2,
            ..request("Urgent")
        };
        // Global DND also holds urgent app toasts. JWM's own critical
        // failures still use the distinct system-toast rule.
        let held_urgent = jwm.post_notification(&mut backend, &urgent, 0);
        assert!(
            jwm.features
                .notifications
                .get(held_urgent)
                .unwrap()
                .suppressed
        );
        assert!(backend.toasts.is_empty());
        assert!(jwm.push_system_toast(
            &mut backend,
            crate::backend::api::ToastNotification {
                title: "Reload failed".into(),
                urgency: 2,
                ..Default::default()
            }
        ));
        assert_eq!(backend.toasts.len(), 1);
        jwm.expire_notification_quiet(&mut backend, timer.deadline - Duration::from_millis(1));
        assert!(jwm.do_not_disturb);
        jwm.expire_notification_quiet(&mut backend, timer.deadline);
        assert!(!jwm.do_not_disturb);
        assert!(
            jwm.features
                .notifications
                .quiet_wakeup(timer.deadline)
                .is_none()
        );
        jwm.post_notification(&mut backend, &request("After"), 0);
        assert_eq!(backend.toasts.len(), 2);
        assert_eq!(jwm.features.notifications.len(), 3);
        assert!(jwm.features.notifications.get(held).unwrap().suppressed);
    }

    #[test]
    fn notification_quiet_timer_never_overrides_manual_or_configured_dnd() {
        use crate::jwm::types::WMArgEnum;
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.notifications = NotificationCenter::new();
        jwm.features
            .notifications
            .reconcile_do_not_disturb(false, false);
        jwm.do_not_disturb = true;
        jwm.start_notification_quiet(&mut backend, 15);
        assert_eq!(jwm.features.notifications.quiet_until(), None);
        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.start_notification_quiet(&mut backend, 30);
        let old = jwm.features.notifications.quiet_timer.unwrap();
        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.end_notification_quiet(&mut backend, old.until_ms);
        jwm.expire_notification_quiet(&mut backend, old.deadline);
        assert!(jwm.do_not_disturb);
        assert!(jwm.features.notifications.quiet_timer.is_none());
        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        jwm.start_notification_quiet(&mut backend, 60);
        let timer = jwm.features.notifications.quiet_timer.unwrap();
        jwm.end_notification_quiet(&mut backend, old.until_ms);
        assert!(
            jwm.features
                .notifications
                .reconcile_do_not_disturb(true, false)
        );
        assert_eq!(
            jwm.features.notifications.quiet_until(),
            Some(timer.until_ms)
        );
        // A new true file setting takes ownership even when DND was already on.
        assert!(
            jwm.features
                .notifications
                .reconcile_do_not_disturb(true, true)
        );
        jwm.expire_notification_quiet(&mut backend, timer.deadline);
        assert!(jwm.do_not_disturb);
        assert_eq!(jwm.features.notifications.quiet_until(), None);
    }

    #[test]
    fn do_not_disturb_still_holds_back_the_toast_and_its_sender() {
        let mut backend = ToastCaptureBackend::new();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.notifications = NotificationCenter::new();
        jwm.do_not_disturb = true;

        jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                app: "dusk builder".into(),
                summary: "Build finished".into(),
                ..Default::default()
            },
            0,
        );
        assert!(backend.toasts.is_empty());
    }
}
