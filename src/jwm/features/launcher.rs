//! What the application launcher knows besides the list of applications.
//!
//! Two things separate a launcher people keep using from one they abandon:
//! it puts what they actually run at the top, and it answers a small question
//! without making them open something else first. Both are arithmetic — one
//! over usage counts, one over the query itself — so both live here, pure and
//! tested, rather than tangled into the panel that draws them.

mod app_filter;
pub(super) use app_filter::AppFields;
use app_filter::AppFilter;
mod clock;
mod contrast;
mod conversion;
mod dates;
mod pins;
mod radix;
pub(super) use contrast::body as contrast_query_body;
pub(crate) use pins::AppPins;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::search_terms::{directional_control, grapheme_tail, lowercase_key, pop_grapheme};
use super::window_query::{Location, WindowFilter, WindowFlags};
use crate::backend::api::LauncherScope;
use crate::backend::compositor_common::row_icons::WINDOW_ROW_GLYPH;
use crate::core::models::{ClientKey, MonitorKey};

/// Where the usage counts live, under the user's data directory.
pub const USAGE_FILE: &str = "launcher-usage";

/// Most launches remembered. Beyond this the least useful entries are
/// dropped: a usage file that grows forever would eventually cost more to
/// read than the ranking is worth.
pub const MAX_TRACKED: usize = 500;

/// A one-KiB ID plus room for the two counters and separators is generous for
/// desktop-file IDs while keeping a damaged or special usage source cheap to
/// reject.
const MAX_USAGE_ID_BYTES: usize = 1024;
const MAX_USAGE_ENTRY_BYTES: u64 = MAX_USAGE_ID_BYTES as u64 + 64;
const MAX_USAGE_BYTES: u64 = MAX_TRACKED as u64 * MAX_USAGE_ENTRY_BYTES;

/// Launches beyond this stop increasing an entry's rank, so an editor opened
/// ten thousand times cannot make everything else unreachable for a month
/// after you stop using it.
const COUNT_CAP: u32 = 50;
static USAGE_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn read_usage(path: &Path) -> io::Result<String> {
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
                "launcher usage source is not a regular file: {}",
                path.display()
            ),
        ));
    }
    if metadata.len() > MAX_USAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "launcher usage file exceeds its size limit",
        ));
    }

    // Keep the descriptor bounded too: metadata may be stale by the time the
    // read starts. The sentinel byte distinguishes an exact-limit file.
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_USAGE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_USAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "launcher usage file exceeds its size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn atomic_write_usage(path: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let candidates = std::iter::repeat_with(|| {
        let sequence = USAGE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        parent.join(format!(
            ".{USAGE_FILE}.tmp-{}-{sequence}",
            std::process::id()
        ))
    })
    .take(128);
    atomic_write_usage_with_candidates(path, contents, candidates)
}

fn atomic_write_usage_with_candidates(
    path: &Path,
    contents: &[u8],
    candidates: impl IntoIterator<Item = std::path::PathBuf>,
) -> io::Result<()> {
    for temporary in candidates {
        match atomic_write_usage_candidate(path, contents, &temporary) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "launcher usage temporary namespace is exhausted",
    ))
}

/// Try one caller-selected temporary name. Cleanup begins only after
/// `create_new` proves this invocation owns the inode; an existing path may
/// belong to another live writer and must never be removed on collision.
fn atomic_write_usage_candidate(path: &Path, contents: &[u8], temporary: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temporary)?;

    let result: io::Result<()> = (|| {
        // `mode` is still filtered through the process umask. Set the final
        // private mode explicitly before the inode becomes visible at `path`.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    // Rename ends our ownership of the temporary pathname. Directory sync
    // failure must not remove a new writer's file at that name.
    result?;
    fs::File::open(parent)?.sync_all()
}

// -------------------------------------------------------------------------
// Frecency
// -------------------------------------------------------------------------

/// How often something was launched, and when it last was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub count: u32,
    /// Unix seconds.
    pub last_used: u64,
}

/// Launch history behind the launcher's ranking.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageStore {
    entries: HashMap<String, Usage>,
    pub(super) pins: AppPins,
}

impl UsageStore {
    /// Read the store from its file format: `count last_used id`, one per
    /// line. Malformed lines are skipped rather than failing the load — a
    /// corrupt ranking file must not cost the user their launcher.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut entries: HashMap<String, Usage> = HashMap::new();
        for line in text.lines() {
            let mut fields = line.splitn(3, ' ');
            let (Some(count), Some(last_used), Some(id)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let (Ok(count), Ok(last_used)) = (count.parse::<u32>(), last_used.parse::<u64>())
            else {
                continue;
            };
            // The id is last precisely because application names contain
            // spaces; everything after the second field is the id.
            if id.is_empty() || id.len() > MAX_USAGE_ID_BYTES || id.chars().any(char::is_control) {
                continue;
            }
            let usage = Usage { count, last_used };
            if let Some(existing) = entries.get_mut(id) {
                *existing = usage;
            } else if entries.len() < MAX_TRACKED {
                entries.insert(id.to_string(), usage);
            }
        }
        Self {
            entries,
            pins: AppPins::default(),
        }
    }

    /// Serialize, keeping only the [`MAX_TRACKED`] best-ranked entries.
    #[must_use]
    pub fn serialize(&self, now: u64) -> String {
        let mut kept: Vec<(&String, &Usage)> = self.entries.iter().collect();
        kept.sort_by(|(left_id, left), (right_id, right)| {
            score(right, now)
                .cmp(&score(left, now))
                .then(left_id.cmp(right_id))
        });
        kept.truncate(MAX_TRACKED);
        // Sorted by id on disk so a diff of the file is readable and a save
        // that changed nothing produces the same bytes.
        kept.sort_by(|(left_id, _), (right_id, _)| left_id.cmp(right_id));
        let mut out = String::new();
        for (id, usage) in kept {
            use std::fmt::Write as _;
            let _ = writeln!(out, "{} {} {id}", usage.count, usage.last_used);
        }
        out
    }

    /// Note that `id` was just launched.
    pub fn record(&mut self, id: &str, now: u64) {
        if id.is_empty() || id.len() > MAX_USAGE_ID_BYTES || id.chars().any(char::is_control) {
            return;
        }
        if let Some(usage) = self.entries.get_mut(id) {
            usage.count = usage.count.saturating_add(1);
            usage.last_used = now;
            return;
        }
        self.entries.insert(
            id.to_string(),
            Usage {
                count: 1,
                last_used: now,
            },
        );

        if self.entries.len() > MAX_TRACKED {
            let least_useful = self
                .entries
                .iter()
                .min_by(|(left_id, left), (right_id, right)| {
                    score(left, now)
                        .cmp(&score(right, now))
                        // Serialization keeps the lexicographically smaller
                        // ID when scores tie; evict the larger one here too.
                        .then_with(|| right_id.cmp(left_id))
                })
                .map(|(id, _)| id.clone());
            if let Some(id) = least_useful {
                self.entries.remove(&id);
            }
        }
    }

    /// How strongly `id` should be preferred, 0 when it has never been used.
    #[must_use]
    pub fn score(&self, id: &str, now: u64) -> u32 {
        self.entries.get(id).map_or(0, |usage| score(usage, now))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Read the store from disk. A missing or unreadable file is an empty
    /// history, not an error: the launcher works without a ranking.
    #[must_use]
    pub fn load() -> Self {
        usage_path()
            .as_deref()
            .map(Self::load_from_path)
            .unwrap_or_default()
    }

    fn load_from_path(path: &Path) -> Self {
        let mut store = read_usage(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default();
        store.pins = AppPins::load(path);
        store
    }

    /// Write the store back. Failures are logged and dropped — losing a
    /// ranking update is not worth interrupting a launch over.
    pub fn save(&self, now: u64) {
        let Some(path) = usage_path() else {
            log::debug!("launcher: no absolute user data directory; history stays in memory");
            return;
        };
        let serialized = self.serialize(now);
        if let Err(error) = atomic_write_usage(&path, serialized.as_bytes()) {
            log::debug!("launcher: {}: {error}", path.display());
        }
    }
}

/// Frecency: recency in coarse buckets, multiplied by a capped launch count.
///
/// Buckets rather than a continuous decay because the ranking only has to be
/// stable and explicable — "used today" beating "used last month" is the
/// whole requirement, and a bucket boundary is far easier to reason about
/// than a half-life when a row moves and the user wonders why.
fn score(usage: &Usage, now: u64) -> u32 {
    let age = now.saturating_sub(usage.last_used);
    let weight = match age {
        0..3_600 => 100,
        3_600..86_400 => 70,
        86_400..604_800 => 50,
        604_800..2_592_000 => 30,
        _ => 10,
    };
    usage.count.min(COUNT_CAP) * weight
}

fn usage_path() -> Option<PathBuf> {
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = dirs::home_dir();
    usage_path_from_dirs(xdg_data_home.as_deref(), home.as_deref())
}

fn usage_path_from_dirs(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    // XDG base directories must be absolute. An empty or relative value is
    // ignored, rather than resolving launch history against the WM's cwd.
    let base = xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share"))
        })?;
    Some(base.join("jwm").join(USAGE_FILE))
}

/// Seconds since the Unix epoch, for callers that only need "now".
#[must_use]
pub fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

// -------------------------------------------------------------------------
// Arithmetic
// -------------------------------------------------------------------------

/// Longest expression the single-line launcher calculator will parse.
/// This also bounds parser recursion from unary operators, parentheses, and
/// right-associative powers for callers outside the interactive panel.
const MAX_EXPRESSION_CHARS: usize = 256;

/// Evaluate `query` as arithmetic, or return `None` if it is not.
///
/// Bare numbers and names remain application searches. Use an operator,
/// a function or an explicit `=pi`. Division by zero returns `None`.
#[must_use]
pub fn evaluate(query: &str) -> Option<f64> {
    let (QueryMode::Answer(value), _) = calculate(query.trim(), false).ok()? else {
        return None;
    };
    Some(value)
}

const CALCULATOR_EXAMPLE: &str = "Try 2 * 3 or 5 km to mi";

// One normalization and one tokenization for arithmetic and conversions.
// Never evaluate or record steps for an incomplete expression followed by text.
fn calculate(
    query: &str,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let text = query.trim_start_matches(['=', '＝']).trim_start();
    if !can_start_quantity(text) || text.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Err(CALCULATOR_EXAMPLE);
    }
    let normalized = math_text(text);
    let (tokens, end) = tokenize(&normalized).ok_or(CALCULATOR_EXAMPLE)?;
    if end != normalized.len() {
        return conversion::convert(&normalized, end, &tokens, explain);
    }
    // A bare "pi" can be an application name. "=pi" explicitly asks for π.
    let explicit_pi = query.starts_with(['=', '＝']) && matches!(tokens.as_slice(), [Token::Pi]);
    let mut steps = Vec::new();
    let value = evaluate_tokens(&tokens, !explicit_pi, explain.then_some(&mut steps))
        .ok_or_else(|| expression_hint(&tokens))?;
    let details = (!steps.is_empty()).then(|| CalculationDetails::arithmetic(&steps));
    Ok((QueryMode::Answer(value), details))
}

// Derive a relevant example only on failure. Reuse the parsed operators
// so full-width input and localized function names get the same guidance.
fn expression_hint(tokens: &[Token]) -> &'static str {
    tokens
        .iter()
        .find_map(|token| match token {
            Token::Call(Function::Change) => {
                Some("Use change(before, after) with a positive starting value")
            }
            Token::Call(Function::Pct) => Some("Use pct(part, whole) with a nonzero whole"),
            Token::Call(Function::Adjust) => Some("Try adjust(240, 15) or adjust(240, -15)"),
            Token::PercentOff => Some("Use a discount from 0% to 100%, e.g. 15% off 240"),
            Token::PercentOf => Some("Try 15% of 240"),
            _ => None,
        })
        .unwrap_or(CALCULATOR_EXAMPLE)
}

fn evaluate_tokens(
    tokens: &[Token],
    require_operator: bool,
    steps: Option<&mut Vec<Operation>>,
) -> Option<f64> {
    // Inspect parsed operators so aliases agree with the tokenizer and a
    // sign inside a scientific literal does not turn a lone number into an
    // expression.
    if require_operator
        && !tokens.iter().any(|token| {
            matches!(
                token,
                Token::Plus
                    | Token::Minus
                    | Token::Star
                    | Token::Slash
                    | Token::Percent
                    | Token::PercentOf
                    | Token::PercentOff
                    | Token::Caret
                    | Token::Call(_)
            )
        })
    {
        return None;
    }
    let mut parser = Parser {
        tokens,
        at: 0,
        steps,
    };
    let value = parser.expression(0)?;
    if parser.at != parser.tokens.len() || !value.is_finite() {
        return None;
    }
    Some(value)
}

/// Read-only explanation produced from the same evaluator as the copied result.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CalculationDetails {
    pub(super) heading: &'static str,
    pub(super) caption: String,
    pub(super) lines: Vec<String>,
}

impl CalculationDetails {
    fn arithmetic(steps: &[Operation]) -> Self {
        // Always finish with the operation that produced the copy target.
        // Formatting only visible steps also bounds the cost of long powers.
        let n = steps.len();
        let lines = if n > 4 {
            vec![
                steps[0].line(),
                steps[1].line(),
                format!("…  {} intermediate steps", n - 3),
                steps[n - 1].line(),
            ]
        } else {
            steps.iter().map(Operation::line).collect()
        };
        Self {
            heading: "Arithmetic",
            caption: if n == 1 {
                "1 step".into()
            } else {
                format!("{n} steps")
            },
            lines,
        }
    }
}

/// Render a result without the noise of binary floating point: `0.30000000004`
/// is a correct answer to `0.1+0.2` and a useless thing to show.
#[must_use]
pub fn format_result(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    // Fixed decimal places erase small nonzero answers. Scientific notation
    // preserves their magnitude while still hiding floating point noise.
    format_decimal(value, 10, value != 0.0 && value.abs() < 1e-10)
}

/// Conversions can span many orders of magnitude. Use 14 significant digits
/// so a byte in GiB keeps its precision and whole inches lose roundoff noise.
pub(super) fn format_conversion(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if !(1e-6..1e15).contains(&value.abs()) {
        return format_decimal(value, 13, true);
    }
    let decimals = (13 - value.abs().log10().floor() as i32).max(0) as usize;
    format_decimal(value, decimals, false)
}

fn format_decimal(value: f64, decimals: usize, scientific: bool) -> String {
    if scientific {
        let scientific = format!("{value:.decimals$e}");
        let (mantissa, exponent) = scientific.split_once('e').expect("scientific notation");
        return format!(
            "{}e{exponent}",
            mantissa.trim_end_matches('0').trim_end_matches('.')
        );
    }
    let rounded = format!("{value:.decimals$}");
    if decimals == 0 {
        return rounded;
    }
    let trimmed = rounded.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

// -------------------------------------------------------------------------
// Windows
// -------------------------------------------------------------------------

/// Longest window title shown. The card sizes itself to its widest line, so
/// one pathological title would otherwise push the panel off the screen.
const MAX_TITLE_CHARS: usize = 52;

/// Longest class shown beside a title, for the same reason: `WM_CLASS` is
/// the client's to set and the X server hands over up to a kilobyte of it.
const MAX_CLASS_CHARS: usize = 24;

/// The prefix that asks for windows and nothing else.
///
/// A leading slash cannot collide with the calculator: `evaluate` parses no
/// expression that begins with an operator, so `/1+1` filters windows rather
/// than computing two.
pub const WINDOWS_PREFIX: char = '/';

/// One already-open window, flattened out of the window manager's client
/// table so the ranking is a unit test rather than a live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEntry {
    /// The handle a focus takes.
    pub id: u64,
    /// Generational identity for updating an already-open row.
    pub(crate) client_key: Option<ClientKey>,
    pub title: String,
    pub class: String,
    pub instance: String,
    /// Zero-based tag index; `None` for a sticky window, which is on all of
    /// them.
    pub tag: Option<usize>,
    /// Every matching workspace, including all configured tags for a sticky window.
    pub(crate) tag_mask: u32,
    /// The monitor that revealing this window would land on.
    pub monitor: i32,
    /// Showing on its own monitor: on one of that monitor's active tags, and
    /// not minimised. Deliberately not "on the screen the user is looking
    /// at" — a window can be plainly visible on the other head, and calling
    /// that hidden is what made rows claim a tag the user was already on.
    pub visible: bool,
    /// Revealing the window stays on the selected monitor.
    pub on_selected_monitor: bool,
    pub minimized: bool,
    pub(crate) flags: WindowFlags,
}

impl WindowEntry {
    pub(super) fn workspace_label(&self) -> String {
        self.tag.map_or_else(
            || "All workspaces".into(),
            |first| workspace_list("Workspace", first, self.tag_mask),
        )
    }

    fn location(&self) -> Location {
        Location {
            tag_mask: self.tag_mask,
            monitor: self.monitor,
            visible: self.visible,
            on_selected_monitor: self.on_selected_monitor,
            minimized: self.minimized,
            sticky: self.tag.is_none() && self.tag_mask != 0,
            flags: self.flags,
        }
    }
}

/// Keep every matching workspace visible in the description, including
/// the one named by a search. Compact consecutive memberships into ranges.
fn workspace_list(noun: &str, first: usize, mask: u32) -> String {
    if mask.count_ones() <= 1 {
        return format!("{noun} {}", first + 1);
    }
    let mut list = format!("{noun}s ");
    let mut remaining = mask;
    while remaining != 0 {
        let start = remaining.trailing_zeros();
        let end = start + (remaining >> start).trailing_ones();
        list.push_str(&(start + 1).to_string());
        if end > start + 1 {
            list.push('–');
            list.push_str(&end.to_string());
        }
        remaining &= u32::MAX.checked_shl(end).unwrap_or(0);
        if remaining != 0 {
            list.push_str(", ");
        }
    }
    list
}

/// What the ranker needs about one application, borrowed rather than copied.
#[derive(Debug, Clone, Copy)]
pub struct AppCandidate<'a> {
    /// Lowercased name and command, the haystack the entry already keeps.
    pub search: &'a str,
    pub aliases: &'a [String],
    /// Lowercase, NFC display name for name filters and stable tie-breaking.
    pub sort_key: &'a str,
    /// This entry's frecency, looked up by the caller.
    pub usage: u32,
    /// Explicit position in Pinned. Only membership matters in ordinary searches.
    pub pin_order: Option<usize>,
    /// A visible desktop entry, rather than an executable discovered on PATH.
    pub desktop: bool,
}

impl<'a> AppCandidate<'a> {
    fn fields(&self) -> AppFields<'a> {
        AppFields {
            search: self.search,
            aliases: self.aliases,
            name: self.sort_key,
            desktop: self.desktop,
        }
    }
}

/// An explicitly registered terminal session. Status comes from the provider,
/// never from a window title. The registry revalidates its revision on activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    pub session_id: String,
    pub title: String,
    pub project_id: String,
    pub provider: String,
    pub host_id: String,
    pub pane_id: String,
    pub status: String,
    pub revision: u64,
    pub(crate) association_token: Option<String>,
    pub monitor_token: String,
    pub monitor: Option<i32>,
    pub tag_mask: u64,
    pub can_reveal: bool,
    search: [SessionSearchKey; 4],
}

// Most session IDs, providers and project paths are already in search form.
// Only retain a separate source for fields changed by case folding or NFC.
// AgentEntry has public fields, so an edited value must bypass a stale key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionSearchKey {
    original: Option<Box<str>>,
    key: Box<str>,
}

impl SessionSearchKey {
    fn new(source: &str) -> Self {
        let key = lowercase_key(source).into_boxed_str();
        Self {
            original: (source != key.as_ref()).then(|| source.into()),
            key,
        }
    }

    fn matches(&self, current: &str) -> bool {
        self.original.as_deref().unwrap_or(&self.key) == current
    }
    fn get(&self, current: &str) -> std::borrow::Cow<'_, str> {
        if self.matches(current) {
            std::borrow::Cow::Borrowed(&self.key)
        } else {
            std::borrow::Cow::Owned(lowercase_key(current))
        }
    }
}

impl AgentEntry {
    pub fn from_snapshot(snapshot: &serde_json::Value) -> Vec<Self> {
        let mut entries = Vec::new();
        Self::update_snapshot(&mut entries, snapshot);
        entries
    }

    /// Reuse each slot's buffers and refresh search keys only when their
    /// source text changes. A window can move or disconnect without a new
    /// provider revision, so every field still comes from this snapshot.
    pub(super) fn update_snapshot(entries: &mut Vec<Self>, snapshot: &serde_json::Value) -> bool {
        use serde_json::Value;
        let mut changed = false;
        let mut count = 0;
        for entry in snapshot
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(1000)
        {
            let Some(session_id) = entry
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 256)
            else {
                continue;
            };
            let Some(revision) = entry.get("revision").and_then(Value::as_u64) else {
                continue;
            };
            let text = |key| {
                let value = entry.get(key).and_then(Value::as_str).unwrap_or("");
                // Limits count Unicode scalars. A short byte string always fits.
                if value.len() > 256
                    && let Some((end, _)) = value.char_indices().nth(256)
                {
                    return &value[..end];
                }
                value
            };
            let title = text("title");
            let project_id = text("project_id");
            let provider = text("provider");
            let host_id = text("host_id");
            let pane_id = text("pane_id");
            let status = text("status");
            let monitor_token = text("monitor_token");
            let association_token = entry
                .get("association_token")
                .and_then(Value::as_str)
                .filter(|token| {
                    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            let monitor = entry
                .get("monitor")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let tag_mask = entry.get("tag_mask").and_then(Value::as_u64).unwrap_or(0);
            let can_reveal = entry
                .get("can_reveal")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let index = count;
            count += 1;
            let fields = [title, project_id, provider, session_id];
            if let Some(row) = entries.get_mut(index) {
                for (stored, value) in [
                    (&mut row.session_id, session_id),
                    (&mut row.title, title),
                    (&mut row.project_id, project_id),
                    (&mut row.provider, provider),
                    (&mut row.host_id, host_id),
                    (&mut row.pane_id, pane_id),
                    (&mut row.status, status),
                    (&mut row.monitor_token, monitor_token),
                ] {
                    if stored != value {
                        value.clone_into(stored);
                        changed = true;
                    }
                }
                for (key, field) in row.search.iter_mut().zip(fields) {
                    if !key.matches(field) {
                        *key = SessionSearchKey::new(field);
                        changed = true;
                    }
                }
                if row.association_token.as_deref() != association_token {
                    row.association_token = association_token.map(str::to_owned);
                    changed = true;
                }
                let current = (revision, monitor, tag_mask, can_reveal);
                if (row.revision, row.monitor, row.tag_mask, row.can_reveal) != current {
                    (row.revision, row.monitor, row.tag_mask, row.can_reveal) = current;
                    changed = true;
                }
                continue;
            }
            entries.push(Self {
                session_id: session_id.to_owned(),
                title: title.to_owned(),
                project_id: project_id.to_owned(),
                provider: provider.to_owned(),
                host_id: host_id.to_owned(),
                pane_id: pane_id.to_owned(),
                status: status.to_owned(),
                revision,
                association_token: association_token.map(str::to_owned),
                monitor_token: monitor_token.to_owned(),
                monitor,
                tag_mask,
                can_reveal,
                search: fields.map(SessionSearchKey::new),
            });
            changed = true;
        }
        changed |= entries.len() != count;
        entries.truncate(count);
        changed
    }

    fn search_fields(&self) -> [std::borrow::Cow<'_, str>; 4] {
        let [title, project, provider, id] = &self.search;
        [
            title.get(&self.title),
            project.get(&self.project_id),
            provider.get(&self.provider),
            id.get(&self.session_id),
        ]
    }

    pub fn row(&self) -> String {
        let status = if self.can_reveal {
            self.status.as_str()
        } else {
            "Disconnected"
        };
        let title = if self.title.is_empty() {
            &self.project_id
        } else {
            &self.title
        };
        let location = match (self.monitor, self.tag_mask) {
            (Some(monitor), mask) if mask != 0 => format!(
                "Display {} / Tag {}",
                i64::from(monitor) + 1,
                mask.trailing_zeros() + 1
            ),
            _ => "location unavailable".into(),
        };
        format!(
            "[Agent] {} · {} · {}/{} · {} · {}",
            ellipsize(&one_line(status), 12),
            location,
            ellipsize(&one_line(&self.provider), 8),
            {
                let pane = one_line(&self.pane_id);
                if pane.chars().nth(10).is_some() {
                    format!("…{}", grapheme_tail(&pane, 8)).into()
                } else {
                    pane
                }
            },
            ellipsize(&one_line(&self.project_id), 18),
            ellipsize(&one_line(title), 28)
        )
    }
}

/// Tie-break only after comparing text across providers. Preserve the
/// existing order for equal matches and use the original index last.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProviderOrder<'a> {
    Session(&'a str),
    Scene(&'a str),
    Window,
    App {
        unpinned: bool,
        usage: Reverse<u32>,
        path_fallback: bool,
        name: &'a str,
    },
}

type Candidate<'a> = ((Reverse<MatchScore>, ProviderOrder<'a>), usize);

fn ranked_rows<'a>(matches: impl Iterator<Item = Candidate<'a>>) -> Vec<LauncherRow> {
    best_matches(matches)
        .into_iter()
        .map(|((_, provider), index)| match provider {
            ProviderOrder::Session(_) => LauncherRow::Session(index),
            ProviderOrder::Scene(_) => LauncherRow::Scene(index),
            ProviderOrder::Window => LauncherRow::Window(index),
            ProviderOrder::App { .. } => LauncherRow::App(index),
        })
        .collect()
}

fn session_needle(mode: &QueryMode) -> Option<&str> {
    match mode {
        QueryMode::Sessions(needle) => Some(needle),
        QueryMode::Search(needle) if !needle.is_empty() && !needle.starts_with('>') => Some(needle),
        _ => None,
    }
}

fn session_matches<'a>(
    query: &'a SearchQuery<'_>,
    sessions: &'a [AgentEntry],
) -> impl Iterator<Item = Candidate<'a>> {
    sessions
        .iter()
        .enumerate()
        .filter_map(move |(index, entry)| {
            let fields = entry.search_fields();
            let score = query.score(fields.iter().map(|s| s.as_ref()), &[])?;
            Some((
                (Reverse(score), ProviderOrder::Session(&entry.session_id)),
                index,
            ))
        })
}

/// Match a prebuilt, bounded index. No provider calls or filesystem access.
pub fn session_rows(mode: &QueryMode, sessions: &[AgentEntry]) -> Vec<LauncherRow> {
    let Some(needle) = session_needle(mode) else {
        return Vec::new();
    };
    ranked_rows(session_matches(&SearchQuery::new(needle), sessions))
}

fn scene_needle(mode: &QueryMode) -> Option<&str> {
    match mode {
        QueryMode::Scenes(needle) => Some(needle),
        QueryMode::Search(needle)
            if needle.chars().nth(1).is_some() && !needle.starts_with('>') =>
        {
            Some(needle)
        }
        _ => None,
    }
}

fn scene_matches<'a>(
    query: &'a SearchQuery<'_>,
    scenes: &'a [super::workscenes::Workscene],
) -> impl Iterator<Item = Candidate<'a>> {
    scenes
        .iter()
        .take(MAX_RESULTS)
        .enumerate()
        .filter_map(move |(index, scene)| {
            let name = lowercase_key(&scene.name);
            let score = query.score(std::iter::once(name.as_str()), &[])?;
            Some(((Reverse(score), ProviderOrder::Scene(&scene.name)), index))
        })
}

pub fn scene_rows(mode: &QueryMode, scenes: &[super::workscenes::Workscene]) -> Vec<LauncherRow> {
    let Some(needle) = scene_needle(mode) else {
        return Vec::new();
    };
    ranked_rows(scene_matches(&SearchQuery::new(needle), scenes))
}

#[derive(Default)]
pub(super) struct LauncherSources<'a> {
    pub windows: &'a [WindowEntry],
    pub sessions: &'a [AgentEntry],
    pub scenes: &'a [super::workscenes::Workscene],
    pub controls: &'a [super::system_ui::LauncherControl],
}

/// Maximum number of rows returned by the launcher, across all providers.
pub(super) const MAX_RESULTS: usize = 128;

/// A merged row retains its identity in the original provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherRow {
    Window(usize),
    App(usize),
    /// Canonical Shell Hub route, shared by pointer and keyboard activation.
    Setting(super::shell_hub::ShellHubRoute),
    /// Focus a specific available control without triggering it.
    Control(super::system_ui::ControlKind),
    Session(usize),
    Scene(usize),
    SplitLayout(SplitLayoutAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitLayoutAction {
    Restore,
    Save,
    Forget,
}

impl SplitLayoutAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Restore => "Restore saved split",
            Self::Save => "Save current split",
            Self::Forget => "Forget saved split",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Restore => {
                "Arrange the two matching floating apps in this workspace using the saved divider position."
            }
            Self::Save => {
                "Remember this split's two app identities and divider position. Replaces the previous saved split."
            }
            Self::Forget => "Remove the saved split layout. Open windows keep their positions.",
        }
    }
}

/// Only an explicit action phrase exposes layout memory. Provider-scoped
/// searches and ordinary app/window queries retain their existing meaning.
pub fn split_layout_rows(mode: &QueryMode) -> Vec<LauncherRow> {
    let QueryMode::Search(query) = mode else {
        return Vec::new();
    };
    let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
    let actions: &[SplitLayoutAction] = match query.as_str() {
        "split" | "分屏" => &[SplitLayoutAction::Restore, SplitLayoutAction::Save],
        "restore split" | "恢复分屏" => &[SplitLayoutAction::Restore],
        "save split" | "保存分屏" => &[SplitLayoutAction::Save],
        "forget split" | "忘记分屏" => &[SplitLayoutAction::Forget],
        _ => &[],
    };
    actions
        .iter()
        .copied()
        .map(LauncherRow::SplitLayout)
        .collect()
}

/// What the query is asking for, decided once so the panel and the ranker
/// cannot disagree about which mode is showing.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryMode {
    /// Arithmetic: the answer replaces the list.
    Answer(f64),
    /// An ISO calendar date or the signed number of days between two dates.
    Date(chrono::NaiveDate),
    DateSpan(i64),
    /// Monday through Friday only, excluding the start of the range.
    WeekdaySpan(i64),
    /// An explicit snapshot or time-zone conversion.
    WorldTime(crate::backend::api::ClockAnswer),
    /// Multiple clocks resolved from the same instant, source first.
    Meeting(std::sync::Arc<[crate::backend::api::ClockAnswer]>),
    Contrast(crate::backend::api::ContrastAnswer),
    /// Exact integer literal, including any sign and base prefix.
    Radix(String),
    /// Display the target unit but copy only the number.
    Conversion {
        value: f64,
        unit: &'static str,
    },
    /// No command or search target while editing an explicit calculation.
    CalculatorHint(&'static str),
    /// Explicit application search, including names that resemble expressions.
    Apps(String),
    /// The subset of the current application catalog pinned by the user.
    Pinned(String),
    /// A leading slash or named window scope, optionally with field filters.
    Windows(String),
    /// The minimized-window picker treats its entire query as ordinary text.
    Restore(String),
    /// Explicit provider filter; existing slash and command prefixes stay intact.
    Settings(String),
    Sessions(String),
    Scenes(String),
    /// Applications, joined by open windows once something is typed.
    Search(String),
}

/// Read the query.
#[must_use]
pub fn parse_query(query: &str) -> QueryMode {
    parse_query_inner(query, false).0
}

/// Only a launcher edit needs a trace. Other callers inspect the mode
/// without allocating or formatting any intermediate values.
pub(super) fn parse_for_panel(query: &str) -> (QueryMode, Option<CalculationDetails>) {
    parse_query_inner(query, true)
}

/// Split only the leading provider. Switching the scope of a search must
/// preserve the user's case, field filters and trailing spaces.
pub(super) fn query_scope(query: &str) -> (LauncherScope, &str) {
    let trimmed = query.trim_start();
    if let Some(rest) = trimmed.strip_prefix(WINDOWS_PREFIX) {
        return (LauncherScope::Windows, rest);
    }
    if let Some((prefix, rest)) = trimmed.split_once([':', '：']) {
        let scope = match prefix.to_ascii_lowercase().as_str() {
            "apps" | "app" | "应用" => LauncherScope::Apps,
            "pinned" | "favorites" | "收藏" | "固定" => LauncherScope::Pinned,
            "windows" | "window" | "窗口" => LauncherScope::Windows,
            "scenes" | "scene" | "场景" => LauncherScope::Scenes,
            "sessions" | "session" | "agent" | "会话" => LauncherScope::Sessions,
            "settings" | "setting" | "设置" => LauncherScope::Settings,
            _ => return (LauncherScope::All, query),
        };
        return (scope, rest);
    }
    (LauncherScope::All, query)
}

/// Keep a clock query in its own heading even while an offset or
/// a city name is incomplete.
pub(super) fn time_query_body(query: &str) -> Option<&str> {
    let (prefix, text) = query.trim_start().split_once([':', '：'])?;
    (prefix.eq_ignore_ascii_case("time") || matches!(prefix, "时间" | "时区")).then_some(text)
}

fn parse_query_inner(query: &str, explain: bool) -> (QueryMode, Option<CalculationDetails>) {
    let (scope, rest) = query_scope(query);
    let needle = || lowercase_key(rest.trim());
    match scope {
        LauncherScope::Apps => return (QueryMode::Apps(needle()), None),
        LauncherScope::Pinned => return (QueryMode::Pinned(needle()), None),
        LauncherScope::Windows => return (QueryMode::Windows(needle()), None),
        LauncherScope::Scenes => return (QueryMode::Scenes(needle()), None),
        LauncherScope::Sessions => return (QueryMode::Sessions(needle()), None),
        LauncherScope::Settings => return (QueryMode::Settings(needle()), None),
        LauncherScope::All => {}
    }
    let trimmed = query.trim();
    if let Some(body) = contrast_query_body(trimmed) {
        return contrast::parse(body, explain);
    }
    if let Some(response) = radix::parse(trimmed, explain) {
        return response;
    }
    if let Some(response) = clock::parse(trimmed, explain) {
        return response;
    }
    if let Some(response) = dates::parse(trimmed, explain) {
        return response;
    }
    match calculate(trimmed, explain) {
        Ok(response) => response,
        Err(message) if trimmed.starts_with(['=', '＝']) => {
            (QueryMode::CalculatorHint(message), None)
        }
        Err(_) => (QueryMode::Search(lowercase_key(trimmed)), None),
    }
}

/// Preserve the original phrase and subsequence ordering. Matching all
/// words independently sits between these two cases, so an alias containing
/// the entire query still outranks scattered words in a name.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum MatchScore {
    Subsequence(usize),
    Words(Reverse<usize>),
    Alias(usize),
    Literal(usize),
    Exact,
}

struct SearchQuery<'a> {
    phrase: &'a str,
    words: Vec<&'a str>,
}

impl<'a> SearchQuery<'a> {
    fn new(phrase: &'a str) -> Self {
        // Tokenize once per search, never per row. Single-token searches
        // and command lines keep the original behavior without allocating.
        let mut words = Vec::new();
        if !phrase.starts_with('>') && phrase.contains(char::is_whitespace) {
            words.extend(phrase.split_whitespace());
            // Try the most selective terms first and skip repeated scans.
            words.sort_unstable_by_key(|word| (Reverse(word.len()), *word));
            words.dedup();
        }
        Self { phrase, words }
    }

    /// All fields are lowercased. A term must be present in a single field,
    /// even when another term matches elsewhere on the same row.
    fn score<'s>(
        &self,
        fields: impl Iterator<Item = &'s str> + Clone,
        aliases: &'s [String],
    ) -> Option<MatchScore> {
        if self.phrase.is_empty() {
            return Some(MatchScore::Subsequence(0));
        }
        // Check inexpensive matches across the entire row before scanning
        // any one field. A later exact match still outranks an earlier prefix.
        let mut prefix = false;
        for field in fields.clone() {
            if field == self.phrase {
                return Some(MatchScore::Exact);
            }
            if !prefix && field.starts_with(self.phrase) {
                prefix = true;
            }
        }
        if prefix {
            return Some(MatchScore::Literal(usize::MAX));
        }
        let best = fields
            .clone()
            .filter_map(|field| score_nonprefix(field, self.phrase))
            .max();
        // A substring score is usize::MAX minus a byte offset.
        if let Some(score) = best.filter(|score| *score > usize::MAX / 2) {
            return Some(MatchScore::Literal(score));
        }
        let mut best = best.map(MatchScore::Subsequence);
        for alias in aliases {
            if let Some(score) = fuzzy_score(alias, self.phrase) {
                // Alias offsets zero and one tie at the best possible score.
                if score >= usize::MAX - 1 {
                    return Some(MatchScore::Alias(usize::MAX - 1));
                }
                // A scattered alias loses one point to the same match in a name.
                let rank = if score > usize::MAX / 2 {
                    MatchScore::Alias(score)
                } else {
                    MatchScore::Subsequence(score.saturating_sub(1))
                };
                best = best.max(Some(rank));
            }
        }
        if self.words.is_empty() || matches!(best, Some(MatchScore::Alias(_))) {
            return best;
        }
        // Prefer earlier occurrences, independent of the order typed. Long
        // client-controlled titles must never overflow the position sum.
        let mut position = 0usize;
        for word in &self.words {
            let mut offset = usize::MAX;
            for field in fields.clone().chain(aliases.iter().map(String::as_str)) {
                if field.starts_with(word) {
                    offset = 0;
                    break;
                }
                if let Some(pos) = field.find(word) {
                    offset = offset.min(pos);
                }
            }
            if offset == usize::MAX {
                return best;
            }
            position = position.saturating_add(offset);
        }
        Some(MatchScore::Words(Reverse(position)))
    }

    fn window_score(&self, entry: &WindowEntry, filter: &WindowFilter<'_>) -> Option<MatchScore> {
        let fields = [entry.title.as_str(), &entry.class, &entry.instance];
        let mut folded = [None, None, None];
        if !filter.matches(fields, &mut folded, || Some(entry.location())) {
            return None;
        }
        if self.phrase.is_empty() {
            return Some(MatchScore::Subsequence(0));
        }
        // Reuse strict filters' keys. Lowercase ASCII titles, classes and
        // instances already have their final spelling and can stay borrowed.
        for (slot, field) in folded.iter_mut().zip(fields) {
            if slot.is_none()
                && field
                    .bytes()
                    .any(|b| !b.is_ascii() || b.is_ascii_uppercase())
            {
                *slot = Some(lowercase_key(field));
            }
        }
        let keys = folded
            .iter()
            .zip(fields)
            .map(|(key, raw)| key.as_deref().unwrap_or(raw));
        self.score(keys, &[])
    }

    fn app_score(&self, app: AppFields<'_>) -> Option<MatchScore> {
        // An alias could supply a missing term. For the common single-field
        // case, a missing byte rules out both word and subsequence matching
        // before either has to scan the entire command.
        let required = self.words.first().copied().unwrap_or(self.phrase);
        if app.aliases.is_empty()
            && let Some(byte) = required.as_bytes().first()
            && !app.search.as_bytes().contains(byte)
        {
            return None;
        }
        self.score(app.search_fields(), app.aliases)
    }
}

/// Keep at most two batches of candidates. The original index breaks ties
/// even across batches, preserving MRU, pin and catalog order at the cutoff.
fn best_matches<K: Ord + Copy>(matches: impl Iterator<Item = (K, usize)>) -> Vec<(K, usize)> {
    let mut rows = Vec::new();
    let mut cutoff = None;
    for row in matches {
        // A row worse than the last winner cannot enter the top results
        // as more matches arrive. Skip it before growing the next batch.
        if cutoff.is_some_and(|limit| row >= limit) {
            continue;
        }
        rows.push(row);
        if rows.len() == MAX_RESULTS * 2 {
            let (_, last, _) = rows.select_nth_unstable(MAX_RESULTS - 1);
            cutoff = Some(*last);
            rows.truncate(MAX_RESULTS);
        }
    }
    rows.sort_unstable();
    rows.truncate(MAX_RESULTS);
    rows
}

/// Rank open windows and applications into one list.
///
/// The rules, in the order they apply:
///
/// 1. What was typed decides. This already held among applications; it now
///    holds across both kinds, so a better-matching application still beats a
///    worse-matching window.
/// 2. On an equal score the window comes first. Focusing something that
///    already exists is one keystroke to undo; a second copy of a browser or
///    an IDE may not be.
/// 3. Windows keep the order they were given, which the caller makes
///    most-recently-focused first.
/// 4. Applications sort by pin, frecency, then name. In the default empty view,
///    desktop entries precede PATH tools with the same frecency.
///
/// An empty query lists applications only, keeping the user's preferred
/// application one Enter away even when several windows are open.
#[must_use]
pub fn rank_rows(
    mode: &QueryMode,
    apps: &[AppCandidate<'_>],
    windows: &[WindowEntry],
) -> Vec<LauncherRow> {
    rank_rows_with_controls(
        mode,
        apps,
        LauncherSources {
            windows,
            ..Default::default()
        },
        AppCandidate::fields,
        |app| app.pin_order,
        |app| app.usage,
    )
}

/// Borrow either the launcher's live catalog or already scored candidates.
/// A text miss should not require a history lookup or a pin lookup. In the
/// Pinned scope filter by membership first and skip history altogether.
pub(super) fn rank_rows_with_controls<'a, T>(
    mode: &QueryMode,
    apps: &'a [T],
    sources: LauncherSources<'_>,
    fields: impl Fn(&'a T) -> AppFields<'a>,
    pin_order: impl Fn(&T) -> Option<usize>,
    usage: impl Fn(&T) -> u32,
) -> Vec<LauncherRow> {
    let LauncherSources {
        windows,
        sessions,
        scenes,
        controls,
    } = sources;
    let (needle, want_apps, want_windows) = match mode {
        QueryMode::Answer(_)
        | QueryMode::Date(_)
        | QueryMode::DateSpan(_)
        | QueryMode::WeekdaySpan(_)
        | QueryMode::WorldTime(_)
        | QueryMode::Meeting(_)
        | QueryMode::Contrast(_)
        | QueryMode::Radix(_)
        | QueryMode::Conversion { .. }
        | QueryMode::CalculatorHint(_) => return Vec::new(),
        QueryMode::Scenes(_) => return scene_rows(mode, scenes),
        QueryMode::Sessions(_) => return session_rows(mode, sessions),
        QueryMode::Apps(needle) | QueryMode::Pinned(needle) => (needle.as_str(), true, false),
        // A bare slash asks for the caller's exact MRU order.
        QueryMode::Windows(needle) | QueryMode::Restore(needle) if needle.is_empty() => {
            return (0..windows.len().min(MAX_RESULTS))
                .map(LauncherRow::Window)
                .collect();
        }
        QueryMode::Windows(needle) | QueryMode::Restore(needle) => (needle.as_str(), false, true),
        QueryMode::Settings(needle) => (needle.as_str(), false, false),
        QueryMode::Search(needle) => (needle.as_str(), true, !needle.is_empty()),
    };

    let mut filters = WindowFilter::default();
    let mut app_filter = AppFilter::default();
    let text = match mode {
        QueryMode::Windows(_) => {
            let Some((words, parsed)) = WindowFilter::ranked(needle) else {
                return Vec::new();
            };
            filters = parsed;
            words
        }
        QueryMode::Apps(_) | QueryMode::Pinned(_) => {
            let Some((words, parsed)) = AppFilter::ranked(needle) else {
                return Vec::new();
            };
            app_filter = parsed;
            words
        }
        _ => needle.into(),
    };
    let query = SearchQuery::new(&text);
    let windows = if want_windows { windows } else { &[] };
    let window_matches = windows.iter().enumerate().filter_map(|(index, entry)| {
        let score = query.window_score(entry, &filters)?;
        Some(((Reverse(score), ProviderOrder::Window), index))
    });

    // With only mandatory window conditions every match has the same
    // score. MRU order already breaks all ties, so stop at the first full
    // page. Ranked words can still bring a later exact match to the top.
    if matches!(mode, QueryMode::Windows(_)) && text.is_empty() {
        return window_matches
            .take(MAX_RESULTS)
            .map(|(_, index)| LauncherRow::Window(index))
            .collect();
    }

    let app_score = |entry: AppFields<'_>| {
        if !app_filter.matches(entry) {
            return None;
        }
        if text.is_empty() {
            return Some(MatchScore::Subsequence(0));
        }
        query.app_score(entry)
    };
    if matches!(mode, QueryMode::Pinned(_)) {
        // In the manually arranged list a query only filters. Keep the
        // stored order even when two names have different match scores.
        if !app_filter.matches_pin(true) {
            return Vec::new();
        }
        let pinned = apps.iter().enumerate().filter_map(|(index, app)| {
            let slot = pin_order(app)?;
            app_score(fields(app))?;
            Some((slot, index))
        });
        return best_matches(pinned)
            .into_iter()
            .map(|(_, index)| LauncherRow::App(index))
            .collect();
    }
    let prefer_desktop = needle.is_empty() && matches!(mode, QueryMode::Search(_));
    let apps = if want_apps { apps } else { &[] };
    let app_matches = apps.iter().enumerate().filter_map(|(index, app)| {
        let entry = fields(app);
        let score = app_score(entry)?;
        let pinned = pin_order(app).is_some();
        if !app_filter.matches_pin(pinned) {
            return None;
        }
        let order = ProviderOrder::App {
            unpinned: !pinned,
            usage: Reverse(usage(app)),
            path_fallback: prefer_desktop && !entry.desktop,
            name: entry.name,
        };
        Some(((Reverse(score), order), index))
    });
    // Apply the cutoff once. Even a full page of fuzzy session matches
    // must leave an exact application or window match reachable.
    let sessions = if session_needle(mode).is_some() {
        sessions
    } else {
        &[]
    };
    let scenes = if scene_needle(mode).is_some() {
        scenes
    } else {
        &[]
    };
    let mut rows = ranked_rows(
        session_matches(&query, sessions)
            .chain(scene_matches(&query, scenes))
            .chain(window_matches)
            .chain(app_matches),
    );
    if rows.len() == MAX_RESULTS {
        return rows;
    }
    if matches!(mode, QueryMode::Settings(_))
        || matches!(mode, QueryMode::Search(needle) if needle.chars().count() >= 2 && !needle.starts_with('>'))
    {
        let mut settings: Vec<_> = super::shell_hub::ShellHubRoute::ALL
            .into_iter()
            .filter(|route| *route != super::shell_hub::ShellHubRoute::Applications)
            .filter_map(|route| {
                if route == super::shell_hub::ShellHubRoute::Theme
                    && matches!(mode, QueryMode::Settings(_))
                    && super::system_ui::SystemUiState::matches_appearance_query(needle)
                {
                    return Some((route, MatchScore::Alias(usize::MAX - 1)));
                }
                let keywords = route.search_terms();
                query
                    .score(keywords.split_whitespace(), &[])
                    .map(|score| (route, score))
            })
            .map(|(route, score)| (LauncherRow::Setting(route), route.label(), score))
            .collect();
        // Preserve ordinary app searches and the existing route order on ties.
        if matches!(mode, QueryMode::Settings(_)) {
            // An exact name or alias such as "dnd" makes a scattered match
            // like "download" noise. Keep substrings, all-word hits and routes.
            let exact = !needle.is_empty()
                && controls.iter().any(|control| {
                    control.title.eq_ignore_ascii_case(needle)
                        || control
                            .kind
                            .search_terms()
                            .split_whitespace()
                            .any(|term| term == needle)
                });
            settings.extend(controls.iter().filter_map(|control| {
                let terms = control.kind.search_terms();
                let title = lowercase_key(control.title);
                let fields = std::iter::once(title.as_str()).chain(terms.split_whitespace());
                query
                    .score(fields, &[])
                    .filter(|score| !exact || !matches!(score, MatchScore::Subsequence(_)))
                    .map(|score| (LauncherRow::Control(control.kind), control.title, score))
            }));
        }
        settings.sort_by_key(|(row, title, score)| {
            (
                Reverse(*score),
                matches!(row, LauncherRow::Control(_)),
                *title,
            )
        });
        rows.extend(
            settings
                .into_iter()
                .take(MAX_RESULTS - rows.len())
                .map(|(row, _, _)| row),
        );
    }
    rows
}

/// Truncating a path hides the distinguishing filename on short lists
/// and in the details pane. Lead with the leaf and retain the nearest
/// directories. Matching and activation always use the original entry.
pub(super) fn window_heading(title: &str, budget: usize) -> std::borrow::Cow<'_, str> {
    let path = title.trim();
    if (path.starts_with('/') || path.starts_with("~/"))
        && let Some((parent, name)) = path.rsplit_once('/')
        && !matches!(parent, "" | "~")
        && !name.trim().is_empty()
    {
        let room = budget.saturating_sub(name.chars().take(budget).count() + 3);
        if room < 2 {
            return std::borrow::Cow::Borrowed(name);
        }
        if parent.chars().nth(room).is_none() {
            return format!("{name} · {parent}").into();
        }
        return format!("{name} · …{}", grapheme_tail(parent, room - 1)).into();
    }
    title.into()
}

/// One window row: a marker, what the window calls itself, and where it is
/// when that is not "right here".
///
/// The row answers "will Enter move me somewhere" before it is pressed.
#[must_use]
pub fn window_row(entry: &WindowEntry) -> String {
    window_row_text(&entry.title, &entry.class, entry.tag, entry.location())
}

/// The switcher refreshes a frozen page from live clients. Borrow the
/// two display fields so a repaint does not copy entire client titles.
pub(super) fn window_row_text(
    title: &str,
    class: &str,
    tag: Option<usize>,
    location: Location,
) -> String {
    let title = one_line(title);
    let class = one_line(class);
    let title = window_heading(&title, MAX_TITLE_CHARS);
    let name = ellipsize(
        if title.is_empty() { &class } else { &title },
        MAX_TITLE_CHARS,
    );
    // The class is worth showing only when the title does not already say it,
    // and it is capped like the title: a client controls its own WM_CLASS,
    // and a thousand-character one would widen the card without limit.
    let class = if class.is_empty() || name.to_lowercase().contains(&class.to_lowercase()) {
        String::new()
    } else {
        format!("  \u{2014}  {}", ellipsize(&class, MAX_CLASS_CHARS))
    };
    let mut where_it_is = Vec::new();
    if location.minimized {
        where_it_is.push("minimised".to_string());
    } else if !location.visible {
        match tag {
            Some(tag) => where_it_is.push(workspace_list("tag", tag, location.tag_mask)),
            None => where_it_is.push("hidden".to_string()),
        }
    }
    // The destination screen matters even when its window first needs to be
    // unminimised or its workspace switched.
    if !location.on_selected_monitor {
        where_it_is.push(format!("screen {}", location.monitor));
    }
    let elsewhere = if where_it_is.is_empty() {
        String::new()
    } else {
        format!("  [{}]", where_it_is.join(", "))
    };
    // fa-window-maximize, inside FontAwesome 4.7. The compositor strips this
    // prefix from the rasterized text of a row whose real icon is being
    // drawn; the bytes here never change (the row-icon band keys on them).
    format!("{WINDOW_ROW_GLYPH}{name}{class}{elsewhere}")
}

/// Collapse a client-controlled string onto one line.
///
/// A window title comes straight from `_NET_WM_NAME` and may contain
/// anything. The panel's contract is one item per visual line — the
/// compositor divides the card's height by the item count to place the
/// selection highlight — so a title with a newline in it would put the
/// highlight on a different row than the one Enter activates. The
/// notifications module collapses control characters for the same reason.
fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    let text = text.trim();
    let line_break = |ch: char| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}');
    // Most row labels can go straight into the final row. Only copy a
    // field when its contents change, including after a live title update.
    let first = if text.is_ascii() {
        text.as_bytes().iter().position(u8::is_ascii_control)
    } else {
        text.find(|ch| directional_control(ch) || line_break(ch))
    };
    let Some(first) = first else {
        return text.into();
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    for ch in text[first..].chars().filter(|&ch| !directional_control(ch)) {
        let ch = if line_break(ch) { ' ' } else { ch };
        if !out.is_empty() || !ch.is_whitespace() {
            out.push(ch);
        }
    }
    out.truncate(out.trim_end().len());
    out.into()
}

fn ellipsize(text: &str, limit: usize) -> std::borrow::Cow<'_, str> {
    if limit == 0 {
        return "".into();
    }
    if text.len() <= limit {
        return text.into();
    }
    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text.into();
    };
    // Replacing a single ASCII character with the ellipsis needs two
    // more bytes. Reserve them before copying the prefix.
    let mut out = String::with_capacity(end + 2);
    out.push_str(&text[..end]);
    pop_grapheme(&mut out);
    out.push('\u{2026}');
    out.into()
}

// -------------------------------------------------------------------------
// Matching
// -------------------------------------------------------------------------

/// How well `needle` matches `haystack`, higher being better.
///
/// A substring match beats every subsequence match, and an earlier one beats
/// a later one, so typing the start of a name puts it on top. Failing that,
/// the characters must appear in order — which is what makes `vsc` find
/// Visual Studio Code.
#[must_use]
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.starts_with(needle) {
        return Some(usize::MAX);
    }
    score_nonprefix(haystack, needle)
}

// Both callers have ruled out an empty query and a matching prefix.
// An equal-length subsequence could only match the entire field.
fn score_nonprefix(haystack: &str, needle: &str) -> Option<usize> {
    if needle.len() >= haystack.len() {
        return None;
    }
    if let [byte] = needle.as_bytes() {
        return haystack.find(char::from(*byte)).map(|at| usize::MAX - at);
    }
    // A substring is also a subsequence. Reject misses before constructing
    // a substring searcher for every field of every row.
    let mut score = 0;
    // ASCII bytes cannot occur inside multibyte UTF-8 characters. A byte scan
    // keeps the exact gap penalties even for multilingual titles.
    let end = if needle.is_ascii() {
        let mut bytes = haystack.as_bytes().iter();
        for (i, byte) in needle.as_bytes().iter().enumerate() {
            let gap = bytes.position(|candidate| candidate == byte)?;
            if bytes.len() < needle.len() - i - 1 {
                return None;
            }
            score = (score + 100usize.saturating_sub(gap)).min(9_999);
        }
        haystack.len() - bytes.len()
    } else {
        if haystack.is_ascii() {
            return None;
        }
        let mut at = 0;
        // Walk the UTF-8 input once. Repeated str::find(char) constructs a new
        // searcher for every query character, particularly costly for long Unicode
        // queries in debug builds. char_indices preserves the original byte-gap
        // scoring while keeping subsequence matching linear in the haystack.
        let mut characters = haystack.char_indices();
        for (needle_at, ch) in needle.char_indices() {
            let (position, _) = characters.find(|&(_, candidate)| candidate == ch)?;
            let rel = position - at;
            at = position + ch.len_utf8();
            // Each remaining exact character needs the same UTF-8 bytes in both
            // strings. Stop an impossible long query before scanning the suffix.
            if haystack.len() - at < needle.len() - needle_at - ch.len_utf8() {
                return None;
            }
            score = (score + 100usize.saturating_sub(rel)).min(9_999);
        }
        at
    };
    // The greedy subsequence ends no later than any literal. Often a
    // literal ends exactly there, even if earlier letters were scattered.
    // Only a later end can still improve the score on a miss.
    let first = end - needle.len();
    if haystack[..end].ends_with(needle) {
        return Some(usize::MAX - first);
    }
    if end == haystack.len() {
        return Some(score);
    }
    // A scattered match can put this byte offset inside a UTF-8 scalar.
    let mut start = first + 1;
    while !haystack.is_char_boundary(start) {
        start += 1;
    }
    Some(
        haystack[start..]
            .find(needle)
            .map_or(score, |at| usize::MAX - (start + at)),
    )
}

// -------------------------------------------------------------------------
// Row icons
// -------------------------------------------------------------------------

// Resolve the artwork once at preview resolution and downsample for the list.
use crate::backend::compositor_common::row_icons::ROW_ICON_DECODE_EDGE;

thread_local! {
    /// One resolver per calling thread — in practice the event thread, which
    /// resolves the visible rows' icons at row-build time. The resolver's own
    /// cache (hits and misses alike) is what makes a per-keystroke re-resolve
    /// cheap; the directory walk a cold answer costs happens once per identity.
    static ROW_ICON_RESOLVER: std::cell::RefCell<xbar_core::app_icon::AppIconResolver> =
        std::cell::RefCell::new(xbar_core::app_icon::AppIconResolver::new(ROW_ICON_DECODE_EDGE));
}

/// Resolve a desktop entry's `Icon=` value to a raster file the compositor can
/// decode. An absolute path is no theme lookup — it is only validated
/// (absolute, bounded, a supported raster extension) without touching the
/// disk; a theme name goes through the cached resolver. `None` leaves the row
/// exactly as it was: no hole where an icon would be.
#[must_use]
pub(crate) fn resolve_row_icon(icon: &str) -> Option<String> {
    let icon = icon.trim();
    if icon.is_empty() {
        return None;
    }
    if std::path::Path::new(icon).is_absolute() {
        return xbar_core::app_icon::AppIcon::new(std::path::PathBuf::from(icon))
            .normalized()
            .map(|icon| icon.path.to_string_lossy().into_owned());
    }
    resolve_app_icon(icon)
}

/// Resolve a window's icon from the identity a compositor actually has: its
/// class, then its instance. The resolver matches desktop entries by name and
/// `StartupWMClass` and caches the answer — including a negative one.
#[must_use]
pub(crate) fn resolve_window_icon(class: &str, instance: &str) -> Option<String> {
    resolve_app_icon(class).or_else(|| resolve_app_icon(instance))
}

fn resolve_app_icon(app_id: &str) -> Option<String> {
    let app_id = app_id.trim();
    if app_id.is_empty() {
        return None;
    }
    ROW_ICON_RESOLVER.with(|resolver| {
        resolver
            .borrow_mut()
            .resolve(app_id)
            .map(|found| found.path.to_string_lossy().into_owned())
    })
}

// -------------------------------------------------------------------------
// Terminal applications
// -------------------------------------------------------------------------

/// The argv to actually run for a launcher choice.
///
/// A desktop entry with `Terminal=true` — an editor, a system monitor, a
/// package manager front end — draws no window of its own. Spawned directly
/// it exits instantly and looks like a launcher that did nothing, so it is
/// handed an execution-capable terminal prefix selected by the prober. The
/// prefix already carries that terminal's execution delimiter (`-e`, `--`,
/// or another declared protocol), so this function only preserves argv
/// boundaries while joining it to the desktop-entry command.
#[must_use]
pub fn launch_command(
    terminal_prefix: &[String],
    command: &[String],
    terminal: bool,
) -> Vec<String> {
    if !terminal || command.is_empty() || terminal_prefix.is_empty() {
        return command.to_vec();
    }
    let mut argv = terminal_prefix.to_vec();
    argv.extend_from_slice(command);
    argv
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token {
    Number(f64),
    Pi,
    // A call includes the opening parenthesis.
    Call(Function),
    Comma,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PercentOf,
    PercentOff,
    Caret,
    Open,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Function {
    Sqrt,
    Cbrt,
    Abs,
    Round,
    Floor,
    Ceil,
    Min,
    Max,
    Sum,
    Avg,
    Pct,
    Change,
    Adjust,
}

impl Function {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "平方根" | "√" => Some(Self::Sqrt),
            "立方根" | "∛" => Some(Self::Cbrt),
            "绝对值" => Some(Self::Abs),
            "四舍五入" => Some(Self::Round),
            "向下取整" => Some(Self::Floor),
            "向上取整" => Some(Self::Ceil),
            "最小值" | "最小" => Some(Self::Min),
            "最大值" | "最大" => Some(Self::Max),
            "求和" | "总和" | "合计" => Some(Self::Sum),
            "平均值" | "平均" => Some(Self::Avg),
            "占比" => Some(Self::Pct),
            "变化率" => Some(Self::Change),
            "调整" => Some(Self::Adjust),
            _ if name.eq_ignore_ascii_case("pct") => Some(Self::Pct),
            _ if name.eq_ignore_ascii_case("change") => Some(Self::Change),
            _ if name.eq_ignore_ascii_case("adjust") => Some(Self::Adjust),
            _ if name.eq_ignore_ascii_case("sqrt") => Some(Self::Sqrt),
            _ if name.eq_ignore_ascii_case("cbrt") => Some(Self::Cbrt),
            _ if name.eq_ignore_ascii_case("abs") => Some(Self::Abs),
            _ if name.eq_ignore_ascii_case("round") => Some(Self::Round),
            _ if name.eq_ignore_ascii_case("floor") => Some(Self::Floor),
            _ if name.eq_ignore_ascii_case("ceil") => Some(Self::Ceil),
            _ if name.eq_ignore_ascii_case("min") => Some(Self::Min),
            _ if name.eq_ignore_ascii_case("max") => Some(Self::Max),
            _ if name.eq_ignore_ascii_case("sum") => Some(Self::Sum),
            _ if name.eq_ignore_ascii_case("avg") => Some(Self::Avg),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Sqrt => "sqrt",
            Self::Cbrt => "cbrt",
            Self::Abs => "abs",
            Self::Round => "round",
            Self::Floor => "floor",
            Self::Ceil => "ceil",
            Self::Min => "min",
            Self::Max => "max",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Pct => "pct",
            Self::Change => "change",
            Self::Adjust => "adjust",
        }
    }

    fn apply(self, args: &[f64]) -> Option<f64> {
        let value = match (self, args) {
            (Self::Sqrt, [x]) => x.sqrt(),
            (Self::Cbrt, [x]) => x.cbrt(),
            (Self::Abs, [x]) => x.abs(),
            (Self::Round, [x]) => x.round(),
            (Self::Floor, [x]) => x.floor(),
            (Self::Ceil, [x]) => x.ceil(),
            (Self::Min, [_, _, ..]) => args.iter().copied().reduce(f64::min)?,
            (Self::Max, [_, _, ..]) => args.iter().copied().reduce(f64::max)?,
            (Self::Sum | Self::Avg, [_, _, ..]) => total(args, self == Self::Avg),
            (Self::Pct, &[part, whole]) => percentage(part, whole)?,
            (Self::Change, &[before, after]) if before > 0. => {
                // Subtract first to retain small differences. Opposite signs
                // can overflow the subtraction even for a modest change.
                let delta = after - before;
                if delta.is_finite() {
                    percentage(delta, before)?
                } else {
                    percentage(after, before)? - 100.
                }
            }
            (Self::Adjust, &[base, rate]) => portion(100. + rate, base)?,
            _ => return None,
        };
        value.is_finite().then_some(value)
    }
}

// Keep 100 in the numerator for small fractions, and in the denominator
// for products. Change the order only if the intermediate would overflow.
fn percentage(part: f64, whole: f64) -> Option<f64> {
    if whole == 0. {
        return None;
    }
    if part == whole {
        return Some(100.);
    }
    let scaled = part * 100.;
    let value = if scaled.is_finite() {
        scaled / whole
    } else {
        (part / whole) * 100.
    };
    (value.is_finite() && (value != 0. || part == 0.)).then_some(value)
}

fn portion(rate: f64, base: f64) -> Option<f64> {
    if rate == 100. {
        return Some(base);
    }
    let product = rate * base;
    let value = if product.is_finite() {
        product / 100.
    } else if rate.abs() >= base.abs() {
        (rate / 100.) * base
    } else {
        rate * (base / 100.)
    };
    (value.is_finite() && (value != 0. || rate == 0. || base == 0.)).then_some(value)
}

// Neumaier summation keeps small addends when larger terms cancel.
// For an average, scale very large arguments by a power of two so that
// the sum fits even when the unscaled total would overflow.
fn total(args: &[f64], average: bool) -> f64 {
    let count = args.len() as f64;
    let scale = if average && args.iter().any(|x| x.abs() > f64::MAX / count) {
        args.len().next_power_of_two() as f64
    } else {
        1.0
    };
    let mut sum = 0.0_f64;
    let mut correction = 0.0;
    for &x in args {
        let value = x / scale;
        let next = sum + value;
        correction += if sum.abs() >= value.abs() {
            (sum - next) + value
        } else {
            (value - next) + sum
        };
        sum = next;
    }
    let result = sum + correction;
    if average {
        result / (count / scale)
    } else {
        result
    }
}

// Normalize IME width and pasted symbols only inside the calculator.
// Searches keep the original query, including its original character widths.
fn math_char(ch: char) -> char {
    match ch {
        '！'..='～' => char::from_u32(u32::from(ch) - 0xfee0).unwrap_or(ch),
        '×' => '*',
        '÷' => '/',
        '−' => '-',
        _ => ch,
    }
}

// Launcher searches are much more common than arithmetic. Don't copy a
// non-numeric title just to discover the first byte cannot start a number.
fn can_start_quantity(text: &str) -> bool {
    let mut chars = text.chars().map(|c| math_char(c).to_ascii_lowercase());
    match chars.next() {
        Some('0'..='9' | '.' | '+' | '-' | '(' | 'π' | 'Π' | '√' | '∛') => true,
        Some('p') => matches!(chars.next(), Some('i' | 'c')),
        Some('圆') => text.starts_with("圆周率"),
        // The longest function name has six characters. Check only the
        // prefix, without normalizing an entire application title.
        Some(
            'a' | 'c' | 'f' | 'm' | 'r' | 's' | '平' | '立' | '绝' | '四' | '向' | '最' | '求'
            | '总' | '合' | '占' | '变' | '调',
        ) => chars.take(6).any(|c| c == '(' || c.is_whitespace()),
        _ => false,
    }
}

fn math_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.is_ascii() && !text.bytes().any(|c| c < b' ') {
        return text.into();
    }
    text.chars()
        .map(|ch| {
            if ch.is_whitespace() {
                ' '
            } else {
                math_char(ch)
            }
        })
        .collect::<String>()
        .into()
}

// Typical calculations fit inline. The expression budget, not the inline
// capacity, limits longer expressions.
type Tokens = smallvec::SmallVec<[Token; 16]>;

// Both arithmetic and conversions scan exactly the same expression. Only
// a conversion may consume a nonempty suffix, and it must be a known unit.
fn tokenize(normalized: &str) -> Option<(Tokens, usize)> {
    let mut tokens = Tokens::new();
    let bytes = normalized.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let ch = bytes[at];
        if ch.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if ch.is_ascii_digit() || ch == b'.' {
            let start = at;
            while at < bytes.len() && (bytes[at].is_ascii_digit() || bytes[at] == b'.') {
                at += 1;
            }
            let mantissa_end = at;
            if matches!(bytes.get(at), Some(b'e' | b'E')) {
                at += 1;
                if matches!(bytes.get(at), Some(b'+' | b'-')) {
                    at += 1;
                }
                let exponent_start = at;
                while at < bytes.len() && bytes[at].is_ascii_digit() {
                    at += 1;
                }
                if at == exponent_start {
                    return None;
                }
            }
            // These offsets advance only over ASCII numeric syntax.
            let value = normalized[start..at].parse::<f64>().ok()?;
            // Parsing 1e-325 as zero would silently change calculations.
            // A zero mantissa such as 0e-325 is still exactly zero.
            if value == 0.0 && bytes[start..mantissa_end].iter().any(|&b| b > b'0') {
                return None;
            }
            tokens.push(Token::Number(value));
            continue;
        }
        let token = match ch {
            b'+' => Token::Plus,
            b'-' => Token::Minus,
            b'*' | b'x' => Token::Star,
            b'/' => Token::Slash,
            b'%' => {
                // '%' alone remains the binary remainder operator. Match
                // a whole word so a partially typed suffix cannot be used.
                let tail = normalized[at + 1..].trim_start();
                if let Some((word, token)) = [("of", Token::PercentOf), ("off", Token::PercentOff)]
                    .into_iter()
                    .find(|(word, _)| {
                        tail.split_at_checked(word.len())
                            .is_some_and(|(name, rest)| {
                                name.eq_ignore_ascii_case(word) && rest.starts_with([' ', '('])
                            })
                    })
                {
                    at = normalized.len() - tail.len() + word.len();
                    tokens.push(token);
                    continue;
                }
                Token::Percent
            }
            b'^' => Token::Caret,
            b'(' => Token::Open,
            b')' => Token::Close,
            b',' => Token::Comma,
            _ => {
                let rest = &normalized[at..];
                if let Some(tail) = rest
                    .strip_prefix(['π', 'Π'])
                    .or_else(|| rest.strip_prefix("圆周率"))
                {
                    at = normalized.len() - tail.len();
                    tokens.push(Token::Pi);
                } else if rest.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("pi")) {
                    at += 2;
                    tokens.push(Token::Pi);
                } else if let Some((name, tail)) = rest.split_once('(')
                    && let Some(function) = Function::parse(name.trim_end())
                {
                    at = normalized.len() - tail.len();
                    tokens.push(Token::Call(function));
                } else {
                    break;
                }
                continue;
            }
        };
        tokens.push(token);
        at += 1;
    }
    (!tokens.is_empty()).then_some((tokens, at))
}

/// At most one per operator in the bounded expression. Keep the original
/// operands until the entire expression has parsed successfully.
enum Operation {
    Binary {
        left: f64,
        symbol: &'static str,
        right: f64,
        result: f64,
    },
    Negate(f64),
    Call {
        function: Function,
        arguments: smallvec::SmallVec<[f64; 4]>,
        result: f64,
    },
}

impl Operation {
    fn line(&self) -> String {
        let mut rounded = false;
        let mut render = |value: f64, operand: bool| {
            let rendered = format_result(value);
            let shown = rendered.parse::<f64>().ok();
            if shown != Some(value) {
                // Keep all digits if shortening an argument would cross an
                // integer or half-integer boundary, e.g. floor(0.29 * 100).
                if operand
                    && let Self::Call {
                        function: function @ (Function::Round | Function::Floor | Function::Ceil),
                        result,
                        ..
                    } = self
                    && shown.is_some_and(|x| function.apply(&[x]) != Some(*result))
                {
                    return value.to_string();
                }
                rounded = true;
            }
            if operand && value < 0. && !matches!(self, Self::Call { .. }) {
                format!("({rendered})")
            } else {
                rendered
            }
        };
        let (text, result) = match *self {
            Self::Binary {
                left,
                symbol,
                right,
                result,
            } => (
                format!("{} {symbol} {}", render(left, true), render(right, true)),
                result,
            ),
            Self::Negate(value) => (format!("−{}", render(value, true)), -value),
            Self::Call {
                function,
                ref arguments,
                result,
            } => {
                let mut text = format!("{}(", function.name());
                for (i, &value) in arguments.iter().enumerate() {
                    if arguments.len() > 4 && (2..arguments.len() - 1).contains(&i) {
                        continue;
                    }
                    if i > 0 {
                        text.push_str(if i > 3 { ", …, " } else { ", " });
                    }
                    text.push_str(&render(value, true));
                }
                text.push(')');
                (text, result)
            }
        };
        let result = render(result, false);
        let relation = if rounded { "≈" } else { "=" };
        format!("{text} {relation} {result}")
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
    steps: Option<&'a mut Vec<Operation>>,
}

impl Parser<'_> {
    /// Precedence climbing. `^` binds tighter than `*`, which binds tighter
    /// than `+`, and `^` associates to the right.
    fn expression(&mut self, min_binding: u8) -> Option<f64> {
        let mut left = self.unary()?;
        loop {
            let (binding, right_associative) = match self.tokens.get(self.at) {
                Some(Token::Plus | Token::Minus) => (1, false),
                Some(
                    Token::Star
                    | Token::Slash
                    | Token::Percent
                    | Token::PercentOf
                    | Token::PercentOff,
                ) => (2, false),
                Some(Token::Caret) => (3, true),
                _ => break,
            };
            if binding < min_binding {
                break;
            }
            let operator = self.tokens[self.at];
            self.at += 1;
            let next_binding = if right_associative {
                binding
            } else {
                binding + 1
            };
            let right = self.expression(next_binding)?;
            let (result, symbol) = match operator {
                Token::Plus => (left + right, "+"),
                Token::Minus => (left - right, "−"),
                Token::Star => (left * right, "×"),
                Token::Slash | Token::Percent if right == 0.0 => return None,
                Token::Slash => (left / right, "÷"),
                Token::Percent => (left % right, "%"),
                Token::PercentOf => (portion(left, right)?, "% of"),
                Token::PercentOff if (0.0..=100.0).contains(&left) => {
                    (portion(100. - left, right)?, "% off")
                }
                Token::Caret => (left.powf(right), "^"),
                _ => return None,
            };
            // Invalid intermediates must not become plausible answers through
            // a later operation such as infinity^0 or NaN^0.
            if !result.is_finite() {
                return None;
            }
            if let Some(steps) = &mut self.steps {
                steps.push(Operation::Binary {
                    left,
                    symbol,
                    right,
                    result,
                });
            }
            left = result;
        }
        Some(left)
    }

    fn unary(&mut self) -> Option<f64> {
        match self.tokens.get(self.at) {
            Some(Token::Minus) => {
                self.at += 1;
                let start = self.at;
                let value = self.expression(3)?;
                // A literal such as -2 already carries its sign as an
                // operand. Show negation only when applied to a subexpression.
                if self.at > start + 1
                    && let Some(steps) = &mut self.steps
                {
                    steps.push(Operation::Negate(value));
                }
                Some(-value)
            }
            Some(Token::Plus) => {
                self.at += 1;
                self.expression(3)
            }
            Some(Token::Number(value)) => {
                let value = *value;
                self.at += 1;
                value.is_finite().then_some(value)
            }
            Some(Token::Pi) => {
                self.at += 1;
                Some(std::f64::consts::PI)
            }
            Some(Token::Open) => {
                self.at += 1;
                let value = self.expression(0)?;
                if self.tokens.get(self.at) != Some(&Token::Close) {
                    return None;
                }
                self.at += 1;
                Some(value)
            }
            Some(Token::Call(function)) => {
                let function = *function;
                self.at += 1;
                let mut arguments = smallvec::SmallVec::new();
                loop {
                    arguments.push(self.expression(0)?);
                    match self.tokens.get(self.at)? {
                        Token::Comma => self.at += 1,
                        Token::Close => break,
                        _ => return None,
                    }
                }
                self.at += 1;
                let result = function.apply(&arguments)?;
                if let Some(steps) = &mut self.steps {
                    steps.push(Operation::Call {
                        function,
                        arguments,
                        result,
                    });
                }
                Some(result)
            }
            _ => None,
        }
    }
}

// -------------------------------------------------------------------------
// The window manager's half
// -------------------------------------------------------------------------

/// A terminal can update its title several times a second. In a mixed
/// application search, only a change in score can affect the merged ranking.
pub(super) fn mixed_window_score_changed(
    needle: &str,
    before: &WindowEntry,
    after: &WindowEntry,
) -> bool {
    let query = SearchQuery::new(needle);
    let filter = WindowFilter::default();
    query.window_score(before, &filter) != query.window_score(after, &filter)
}

impl crate::jwm::Jwm {
    /// Copy a query selection or the original title of the current live
    /// window result. No reveal, restore, launch or usage update belongs here.
    pub(crate) fn copy_launcher_window_title(
        &mut self,
        backend: &mut dyn crate::backend::api::Backend,
    ) {
        if !self.features.system_ui.is_launcher()
            || backend.compositor_session_locked()
            || self
                .state
                .sel_mon
                .is_some_and(|key| self.monitor_key_is_locked(key))
        {
            return;
        }
        if self.system_ui_dirty {
            self.sync_system_ui(backend);
            return;
        }
        let selection = self
            .features
            .system_ui
            .selected_search_text(self.system_ui_query_replace)
            .map(str::to_owned);
        let selecting_text = selection.is_some();
        let text = if let Some(selection) = selection {
            selection
        } else {
            let Some((window, key)) = self.features.system_ui.launcher_copy_title_target() else {
                return;
            };
            let win = crate::backend::common_define::WindowId::from_raw(window);
            if self.wintoclient(win) != Some(key)
                || self.client_is_on_locked_monitor(key)
                || !self.refresh_launcher_window_location(key)
            {
                return;
            }
            if self.system_ui_dirty
                || self.features.system_ui.launcher_copy_title_target() != Some((window, key))
            {
                self.sync_system_ui(backend);
                return;
            }
            let Some(client) = self.state.clients.get(key) else {
                return;
            };
            client.name.clone()
        };
        if backend.set_clipboard_text(&text) {
            self.record_clipboard(&text);
            if !selecting_text {
                self.close_system_ui(backend);
                self.push_system_toast(
                    backend,
                    crate::backend::api::ToastNotification {
                        title: "Window title copied".into(),
                        timeout_ms: 1800,
                        ..Default::default()
                    },
                );
            }
        } else {
            self.push_system_toast(
                backend,
                crate::backend::api::ToastNotification {
                    title: "Could not copy text".into(),
                    timeout_ms: 1800,
                    ..Default::default()
                },
            );
        }
    }

    /// Flatten the open windows for the launcher, most-recently-focused first
    /// on the monitor the user is looking at.
    ///
    /// Capture membership and MRU order on open. Property changes keep
    /// these identities in place while updating the displayed matches.
    pub(crate) fn launcher_window_snapshot(&self) -> Vec<WindowEntry> {
        let tag_mask = crate::config::CONFIG.load().tagmask();
        let mut ordered: Vec<MonitorKey> = Vec::new();
        // The monitor in front of the user first, so its windows rank ahead
        // of the ones on the other screen.
        ordered.extend(self.state.sel_mon);
        ordered.extend(
            self.state
                .monitor_order
                .iter()
                .copied()
                .filter(|key| Some(*key) != self.state.sel_mon),
        );

        let mut entries = Vec::new();
        for monitor_key in ordered {
            let Some(stack) = self.state.monitor_stack.get(monitor_key) else {
                continue;
            };
            entries.extend(
                stack
                    .iter()
                    .filter_map(|&key| self.launcher_window_entry(key, tag_mask, None)),
            );
        }
        entries
    }

    fn launcher_window_entry(
        &self,
        client_key: ClientKey,
        all_tags: u32,
        previous_location: Option<&WindowEntry>,
    ) -> Option<WindowEntry> {
        let client = self.state.clients.get(client_key)?;
        let monitor_key = client.mon?;
        let monitor = self.state.monitors.get(monitor_key)?;
        // Do not describe shell chrome, swallowed terminals, parked
        // scratchpads, or windows behind a locked monitor's shade.
        if self.monitor_is_locked(monitor.num)
            || client.state.is_swallowed
            || client.state.is_dock
            || client.state.is_desktop
            || (client.state.tags == 0 && !client.state.is_sticky)
        {
            return None;
        }
        let location = self.window_search_location(client_key, client, all_tags)?;
        let tag = (!location.sticky && location.tag_mask != 0)
            .then(|| location.tag_mask.trailing_zeros() as usize);
        // A late class change on the focused window can refresh the whole
        // application group, even if the origin's own flags did not change.
        if previous_location.is_some_and(|old| {
            old.tag == tag
                && old.location() == location
                && (!location.flags.contains(WindowFlags::FOCUSED)
                    || (old.class == client.class && old.instance == client.instance))
        }) {
            return None;
        }
        Some(WindowEntry {
            id: client.win.raw(),
            client_key: Some(client_key),
            title: client.name.clone(),
            class: client.class.clone(),
            instance: client.instance.clone(),
            tag,
            tag_mask: location.tag_mask,
            monitor: location.monitor,
            visible: location.visible,
            on_selected_monitor: location.on_selected_monitor,
            minimized: location.minimized,
            flags: location.flags,
        })
    }

    /// Re-read a single candidate on retag, move, title or class events.
    /// Only a matching client generation may refresh the original row.
    /// Returns whether that client is still eligible for this snapshot.
    pub(crate) fn refresh_launcher_window_location(&mut self, client_key: ClientKey) -> bool {
        use super::system_ui::SystemUiState;
        if self.features.system_ui.is_window_switcher() {
            self.mark_system_ui_dirty();
        }

        let SystemUiState::Launcher { windows, .. } = &self.features.system_ui else {
            return false;
        };
        let Some(index) = windows
            .iter()
            .position(|entry| entry.client_key == Some(client_key))
        else {
            // The focused client need not be one of the opening candidates
            // (for example, when restoring only minimized windows).
            if self.get_selected_client_key() == Some(client_key) {
                self.refresh_launcher_locations();
            }
            return false;
        };
        let tag_mask = crate::config::CONFIG.load().tagmask();
        let Some(updated) = self.launcher_window_entry(client_key, tag_mask, None) else {
            return false;
        };
        // Re-rank peers and the changed origin together. Never briefly
        // highlight another result while replacing the app or shared tags.
        if updated.flags.contains(WindowFlags::FOCUSED)
            && (windows[index].tag_mask != updated.tag_mask
                || windows[index].class != updated.class
                || windows[index].instance != updated.instance)
        {
            self.refresh_launcher_locations();
        } else if self
            .features
            .system_ui
            .update_launcher_window(index, updated)
        {
            self.mark_system_ui_dirty();
        }
        true
    }

    /// A view or monitor switch can change several matches at once. Update
    /// the snapshot in place and rank once, preserving the highlighted ID.
    pub(crate) fn refresh_launcher_locations(&mut self) {
        if self.features.system_ui.is_window_switcher() {
            self.mark_system_ui_dirty();
        }
        let super::system_ui::SystemUiState::Launcher { windows, .. } = &self.features.system_ui
        else {
            return;
        };
        let mask = crate::config::CONFIG.load().tagmask();
        let changes: Vec<_> = windows
            .iter()
            .enumerate()
            .filter_map(|(index, old)| {
                let updated = self.launcher_window_entry(old.client_key?, mask, Some(old))?;
                Some((index, updated))
            })
            .collect();
        if !changes.is_empty() && self.features.system_ui.update_launcher_windows(changes) {
            self.mark_system_ui_dirty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600;
    const DAY: u64 = 86_400;
    const WEEK: u64 = 604_800;
    const NOW: u64 = 1_800_000_000;

    #[test]
    fn settings_provider_is_explicit_and_does_not_replace_existing_prefixes() {
        use super::super::shell_hub::ShellHubRoute;
        assert_eq!(
            rank_rows(&parse_query("settings: 主题"), &[], &[]),
            vec![LauncherRow::Setting(ShellHubRoute::Theme)]
        );
        for query in [
            "settings: motion",
            "设置：字体 18",
            "settings: compact",
            "settings: glass dark",
        ] {
            assert_eq!(
                rank_rows(&parse_query(query), &[], &[]).first(),
                Some(&LauncherRow::Setting(ShellHubRoute::Theme)),
                "{query}"
            );
        }
        assert_eq!(
            rank_rows(&parse_query("settings: 远控"), &[], &[]),
            vec![LauncherRow::Setting(ShellHubRoute::RemoteControl)]
        );
        assert!(
            rank_rows(&parse_query("settings:"), &[], &[])
                .iter()
                .all(|row| matches!(row, LauncherRow::Setting(_)))
        );
        assert!(rank_rows(&parse_query("/theme"), &[], &[]).is_empty());
        assert!(rank_rows(&parse_query(">theme"), &[], &[]).is_empty());
        assert!(matches!(parse_query("2+2"), QueryMode::Answer(4.0)));
    }

    fn scene(name: &str) -> super::super::workscenes::Workscene {
        super::super::workscenes::Workscene {
            name: name.into(),
            outputs: Vec::new(),
            sessions: Vec::new(),
            applications: Vec::new(),
        }
    }

    #[test]
    fn whole_fields_beat_prefixes_across_providers_and_in_later_window_fields() {
        use LauncherRow::{App, Scene, Session, Window};
        let apps = [
            app("jwm helper helper", "jwm helper", 50),
            app("jwm /usr/bin/jwm", "jwm", 0),
        ];
        let windows = [
            window(1, "JWM Notes", "JWM"),
            window(2, "JWM Report", "editor"),
        ];
        let scenes = [scene("JWM Development")];
        let sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[{
            "session_id":"s", "title":"JWM Project", "revision":1
        }]}));
        let rows = rank_rows_with_controls(
            &parse_query("JWM"),
            &apps,
            LauncherSources {
                windows: &windows,
                scenes: &scenes,
                sessions: &sessions,
                ..Default::default()
            },
            AppCandidate::fields,
            |app| app.pin_order,
            |app| app.usage,
        );
        assert_eq!(
            rows[..6],
            [Window(0), App(1), Session(0), Scene(0), Window(1), App(0)]
        );
    }

    #[test]
    fn apps_prefix_limits_the_list_and_keeps_the_rest_literal() {
        let apps = [app("theme", "theme", 0)];
        let windows = [window(1, "Theme", "settings")];
        let sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[{
            "session_id":"theme", "revision":1
        }]}));
        let scenes = [scene("Theme")];
        for prefix in ["apps:", "App:", "APPS：", "应用:", "应用："] {
            let mode = parse_query(&format!("  {prefix} Theme "));
            assert_eq!(mode, QueryMode::Apps("theme".into()));
            assert_eq!(rank_rows(&mode, &apps, &windows), [LauncherRow::App(0)]);
            assert!(session_rows(&mode, &sessions).is_empty());
            assert!(scene_rows(&mode, &scenes).is_empty());
        }
        for rest in ["", "1+1", "/editor", "settings: theme", "> foo"] {
            assert_eq!(
                parse_query(&format!("apps:{rest}")),
                QueryMode::Apps(rest.into())
            );
        }
        assert_eq!(
            parse_query("myapp:Theme"),
            QueryMode::Search("myapp:theme".into())
        );
    }

    #[test]
    fn each_provider_accepts_unordered_terms_and_case_insensitive_prefixes() {
        use super::super::shell_hub::ShellHubRoute;
        for query in [
            "SETTINGS: desktop Remote",
            "设置： 远程 桌面",
            "remote desktop",
        ] {
            assert_eq!(
                rank_rows(&parse_query(query), &[], &[]),
                [LauncherRow::Setting(ShellHubRoute::RemoteControl)]
            );
        }
        let sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[{
            "session_id":"alpha", "provider":"forge", "project_id":"jwm", "revision":1
        }]}));
        assert_eq!(
            session_rows(&parse_query("Agent: JWM forge"), &sessions),
            [LauncherRow::Session(0)]
        );
        let scenes = [scene("JWM 开发")];
        assert_eq!(
            scene_rows(&parse_query("Scenes: 开发 JWM"), &scenes),
            [LauncherRow::Scene(0)]
        );
    }

    #[test]
    fn session_snapshot_bounds_unicode_and_shares_unchanged_search_keys() {
        let id = "é".repeat(128);
        let title = "🙂".repeat(256);
        let mut sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[
            {"session_id":format!("{id}x"),"revision":1},
            {"session_id":id,"title":format!("{title}x"),"project_id":"Cafe\u{301}",
             "provider":"forge","revision":1,"monitor":i32::MAX,"tag_mask":1},
        ]}));
        assert_eq!(sessions.len(), 1);
        let session = &mut sessions[0];
        assert_eq!(session.title, title);
        assert_eq!(session.session_id, id);
        assert_eq!(session.search[0].original, None);
        assert_eq!(session.search[1].original.as_deref(), Some("Cafe\u{301}"));
        assert_eq!(session.search[2].original, None);
        assert_eq!(session.search[3].original, None);
        assert_eq!(session.search_fields()[1], "café");
        assert!(session.row().contains("Display 2147483648"));
        session.provider = "FROST".into();
        assert_eq!(session.search_fields()[2], "frost");
    }

    #[test]
    fn session_refresh_updates_every_field_and_keeps_unchanged_unicode_keys() {
        use serde_json::json;
        let mut data = json!({"sessions":[
            {"session_id":"one","title":"Cafe\u{301}","project_id":"Project","provider":"forge",
             "host_id":"a","pane_id":"1","revision":7,"status":"running",
             "association_token":"a".repeat(64),"monitor_token":"left","monitor":1,
             "tag_mask":3,"can_reveal":true},
            {"session_id":"two","revision":3}
        ]});
        let mut rows = AgentEntry::from_snapshot(&data);
        assert!(!AgentEntry::update_snapshot(&mut rows, &data));
        let key = rows[0].search[0].key.as_ptr();
        // A lease expiry and a display change need not advance the revision.
        data["sessions"][0]["status"] = json!("disconnected");
        data["sessions"][0]["can_reveal"] = json!(false);
        data["sessions"][0]["monitor"] = json!(-2);
        data["sessions"][0]["tag_mask"] = json!(4);
        assert!(AgentEntry::update_snapshot(&mut rows, &data));
        assert_eq!(rows, AgentEntry::from_snapshot(&data));
        assert_eq!(rows[0].search[0].key.as_ptr(), key);
        assert_eq!(rows[0].search_fields()[0], "café");

        // A malformed row still consumes one input slot, but no output row.
        data["sessions"][0] = json!({"session_id":"bad","revision":"bad"});
        assert!(AgentEntry::update_snapshot(&mut rows, &data));
        assert_eq!(rows, AgentEntry::from_snapshot(&data));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "two");
        assert_eq!(rows[0].association_token, None);
        assert!(AgentEntry::update_snapshot(&mut rows, &json!(null)));
        assert!(rows.is_empty());
    }

    #[test]
    fn agent_search_cache_never_hides_edits_to_public_metadata() {
        let mut sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[{
            "session_id":"old-session","title":"Alpha","project_id":"Oldproject",
            "provider":"forge","revision":1,"can_reveal":true
        }]}));
        assert_eq!(
            session_rows(&QueryMode::Sessions("alpha".into()), &sessions).len(),
            1
        );
        sessions[0].title = "Beta".into();
        sessions[0].project_id = "Newproject".into();
        sessions[0].provider = "frost".into();
        sessions[0].session_id = "new-session".into();
        assert!(session_rows(&QueryMode::Sessions("alpha".into()), &sessions).is_empty());
        for needle in ["beta", "newproject", "frost", "new-session"] {
            assert_eq!(
                session_rows(&QueryMode::Sessions(needle.into()), &sessions).len(),
                1
            );
        }
    }

    #[test]
    fn agent_rows_keep_target_location_before_long_labels_without_shortening_identity() {
        let pane = "common-pane-prefix-12345678";
        let entries = AgentEntry::from_snapshot(
            &serde_json::json!({"sessions":[{"session_id":"stable", "revision":1, "project_id":"cplus", "provider":"forge", "pane_id":pane, "title":"An unusually long title that would otherwise push location off screen", "status":"waiting", "can_reveal":true, "monitor":1, "tag_mask":4}]}),
        );
        let entry = &entries[0];
        let row = entry.row();
        assert!(row.find("Display 2").unwrap() < row.find("cplus").unwrap());
        assert!(row.contains("Tag 3") && row.contains("…12345678"));
        assert_eq!(entry.pane_id, pane);
        assert_eq!(entry.session_id, "stable");
    }

    #[test]
    fn agent_search_uses_registered_identity_and_reports_disconnected_status() {
        let sessions = AgentEntry::from_snapshot(&serde_json::json!({"sessions":[{
            "session_id":"stable-123", "project_id":"cplus", "provider":"Forge", "title":"compile",
            "pane_id":"pane-2", "status":"waiting", "revision":42, "can_reveal":true
        }, {"session_id":"lost", "project_id":"cplus", "revision":43}]}));
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            session_rows(&parse_query("sessions: stable-123"), &sessions),
            vec![LauncherRow::Session(0)]
        );
        assert_eq!(session_rows(&parse_query("/cplus"), &sessions), vec![]);
        assert!(sessions[0].row().contains("waiting"));
        assert!(sessions[1].row().contains("Disconnected"));
    }

    #[test]
    fn recent_use_outranks_old_use() {
        let mut store = UsageStore::default();
        store.record("today", NOW - HOUR * 2);
        store.record("last-month", NOW - DAY * 40);
        store.record("last-month", NOW - DAY * 40);
        store.record("last-month", NOW - DAY * 40);
        assert!(store.score("today", NOW) > store.score("last-month", NOW));
    }

    #[test]
    fn frequent_use_outranks_a_single_use_at_the_same_age() {
        let mut store = UsageStore::default();
        for _ in 0..5 {
            store.record("often", NOW - HOUR);
        }
        store.record("once", NOW - HOUR);
        assert!(store.score("often", NOW) > store.score("once", NOW));
    }

    #[test]
    fn a_huge_count_cannot_hold_a_row_forever() {
        let mut store = UsageStore::default();
        for _ in 0..10_000 {
            store.record("ancient", NOW - DAY * 400);
        }
        for _ in 0..10 {
            store.record("current", NOW - HOUR);
        }
        // Ten launches this hour beat ten thousand a year ago. Uncapped they
        // would not: the count alone would be two hundred times larger, and
        // the top of the list would be frozen for as long as the user lives.
        assert!(store.score("current", NOW) > store.score("ancient", NOW));
    }

    #[test]
    fn something_never_launched_scores_nothing() {
        assert_eq!(UsageStore::default().score("unknown", NOW), 0);
    }

    #[test]
    fn the_store_survives_a_round_trip_including_names_with_spaces() {
        let mut store = UsageStore::default();
        store.record("Text Editor", NOW - HOUR);
        store.record("Text Editor", NOW - HOUR);
        store.record("firefox", NOW - WEEK);
        let restored = UsageStore::parse(&store.serialize(NOW));
        assert_eq!(restored, store);
        assert_eq!(
            restored.score("Text Editor", NOW),
            store.score("Text Editor", NOW)
        );
    }

    #[test]
    fn a_corrupt_line_costs_that_line_and_nothing_else() {
        let store = UsageStore::parse(
            "3 1800000000 good\nnonsense\n\n1 notanumber bad\n7 1800000000 also good\n",
        );
        assert_eq!(store.len(), 2);
        assert!(store.score("good", NOW) > 0);
        assert!(store.score("also good", NOW) > 0);
        assert_eq!(store.score("bad", NOW), 0);
    }

    #[test]
    fn usage_path_prefers_an_absolute_xdg_directory_without_requiring_home() {
        let expected = PathBuf::from("/data/user/jwm/launcher-usage");
        for home in [None, Some(Path::new("/home/user"))] {
            assert_eq!(
                usage_path_from_dirs(Some(Path::new("/data/user")), home),
                Some(expected.clone())
            );
        }
    }

    #[test]
    fn usage_path_ignores_empty_and_relative_xdg_directories() {
        for xdg in [None, Some(""), Some("data"), Some("../data")] {
            assert_eq!(
                usage_path_from_dirs(xdg.map(Path::new), Some(Path::new("/home/user"))),
                Some(PathBuf::from("/home/user/.local/share/jwm/launcher-usage"))
            );
        }
    }

    #[test]
    fn usage_path_is_unavailable_without_an_absolute_user_directory() {
        for xdg in [None, Some(""), Some("data")] {
            for home in [None, Some(""), Some("home/user")] {
                assert_eq!(
                    usage_path_from_dirs(xdg.map(Path::new), home.map(Path::new)),
                    None
                );
            }
        }
    }

    #[test]
    fn usage_ids_cannot_inject_persisted_rows() {
        let mut store = UsageStore::default();
        for id in [
            "bad\n99 123 injected",
            "bad\rname",
            "bad\tname",
            "bad\0name",
        ] {
            store.record(id, NOW);
        }
        store.record("Text Editor", NOW);
        let restored = UsageStore::parse(&store.serialize(NOW));
        assert_eq!(restored.len(), 1);
        assert!(restored.score("Text Editor", NOW) > 0);
        assert_eq!(restored.score("injected", NOW), 0);
        assert!(UsageStore::parse("1 123 bad\tname\n").is_empty());
    }

    #[test]
    fn usage_parse_bounds_unique_entries_and_identifier_size() {
        let mut text = (0..MAX_TRACKED + 20)
            .map(|index| format!("1 {NOW} app{index:04}\n"))
            .collect::<String>();
        // Existing entries may still be refreshed after the unique-entry
        // budget is full; only further allocation is refused.
        text.push_str(&format!("9 {NOW} app0000\n"));
        let store = UsageStore::parse(&text);

        assert_eq!(store.len(), MAX_TRACKED);
        assert_eq!(store.entries["app0000"].count, 9);
        assert_eq!(store.score(&format!("app{MAX_TRACKED:04}"), NOW), 0);

        let oversized = "x".repeat(MAX_USAGE_ID_BYTES + 1);
        assert!(UsageStore::parse(&format!("1 {NOW} {oversized}\n")).is_empty());

        let mut recorded = UsageStore::default();
        recorded.record(&oversized, NOW);
        assert!(recorded.is_empty());

        for index in 0..MAX_TRACKED + 20 {
            recorded.record(&format!("runtime{index:04}"), NOW - index as u64 * HOUR);
        }
        assert_eq!(recorded.len(), MAX_TRACKED);
    }

    #[test]
    fn usage_load_rejects_oversized_files_and_special_sources() {
        use std::os::unix::ffi::OsStrExt as _;

        let sequence = USAGE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "jwm-launcher-load-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();

        let oversized = root.join("oversized");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_USAGE_BYTES + 1)
            .unwrap();
        assert!(UsageStore::load_from_path(&oversized).is_empty());

        let fifo = root.join("fifo");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
        // Opening a FIFO for a normal blocking read would hang here until a
        // writer appeared. The loader must reject it immediately instead.
        assert!(UsageStore::load_from_path(&fifo).is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saving_drops_the_least_useful_entries_first() {
        let mut store = UsageStore::default();
        for index in 0..MAX_TRACKED + 10 {
            // Older and less used as the index grows.
            let id = format!("app{index:04}");
            store.record(&id, NOW - index as u64 * DAY);
        }
        store.record("keeper", NOW);
        let kept = UsageStore::parse(&store.serialize(NOW));
        assert_eq!(kept.len(), MAX_TRACKED);
        assert!(
            kept.score("keeper", NOW) > 0,
            "the freshest entry was dropped"
        );
        assert_eq!(kept.score("app0509", NOW), 0, "the stalest entry was kept");
    }

    #[test]
    fn usage_save_accepts_a_bare_relative_filename() {
        struct RemoveFile(std::path::PathBuf);
        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let sequence = USAGE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::path::PathBuf::from(format!(
            ".jwm-usage-relative-test-{}-{sequence}",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _cleanup = RemoveFile(path.clone());
        drop(file);
        atomic_write_usage(&path, b"3 1800000000 firefox\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"3 1800000000 firefox\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn usage_save_replaces_a_symlink_without_touching_its_target() {
        let sequence = USAGE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "jwm-launcher-usage-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim");
        fs::write(&victim, "unchanged").unwrap();
        let path = root.join(USAGE_FILE);
        std::os::unix::fs::symlink(&victim, &path).unwrap();

        atomic_write_usage(&path, b"3 1800000000 firefox\n").unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "unchanged");
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "3 1800000000 firefox\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usage_temp_collision_never_removes_an_unowned_file() {
        let root = std::env::temp_dir().join(format!(
            "jwm-launcher-collision-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join(USAGE_FILE);
        let occupied = root.join("occupied.tmp");
        let available = root.join("available.tmp");
        fs::write(&occupied, b"other writer").unwrap();

        atomic_write_usage_with_candidates(&path, b"ours", [occupied.clone(), available.clone()])
            .unwrap();
        assert_eq!(fs::read(&occupied).unwrap(), b"other writer");
        assert_eq!(fs::read(&path).unwrap(), b"ours");
        assert!(!available.exists());

        let occupied_two = root.join("occupied-two.tmp");
        fs::write(&occupied_two, b"second writer").unwrap();
        let error = atomic_write_usage_with_candidates(
            &path,
            b"replacement",
            [occupied.clone(), occupied_two.clone()],
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"ours");
        assert_eq!(fs::read(&occupied).unwrap(), b"other writer");
        assert_eq!(fs::read(&occupied_two).unwrap(), b"second writer");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scattered_matches_keep_the_first_possible_literal_and_original_byte_offsets() {
        for (haystack, needle) in [
            ("compile cplus task", "cplus"),
            ("a-b-c abc abc", "abc"),
            ("a界bc abc", "abc"),
            ("abc🐕de xyz abcde", "abcde"),
            ("中🐕文 中文中文", "中文"),
            ("a🐕b", "ab"),
            ("中🐕文", "中文"),
            ("aaa", "aa"),
        ] {
            let score = fuzzy_score(haystack, needle).unwrap();
            if let Some(at) = haystack.find(needle) {
                assert_eq!(score, usize::MAX - at, "{haystack:?}");
            } else {
                assert_eq!(score, 196, "{haystack:?}");
            }
        }
    }

    #[test]
    fn fuzzy_ranking_handles_long_titles_and_keeps_substrings_above_subsequences() {
        let late = format!("{}needle", "x".repeat(20_000));
        let long_query = "a".repeat(200);
        let subsequence = "ab".repeat(200);
        let late_score = fuzzy_score(&late, "needle").unwrap();
        let subsequence_score = fuzzy_score(&subsequence, &long_query).unwrap();
        assert!(late_score > subsequence_score);
        assert!(fuzzy_score("needle", "needle").unwrap() > late_score);
        assert!(fuzzy_score(&long_query, &long_query).unwrap() > subsequence_score);

        let earlier = format!("{}needle", "x".repeat(10_001));
        let unicode_late = format!("{}needle", "界".repeat(7_000));
        assert!(fuzzy_score(&earlier, "needle").unwrap() > late_score);
        assert!(late_score > fuzzy_score(&unicode_late, "needle").unwrap());
        let windows = [
            window(1, &unicode_late, ""),
            window(2, &late, ""),
            window(3, &earlier, ""),
            window(4, "n e e d l e", ""),
        ];
        assert_eq!(
            rank_rows(&parse_query("needle"), &[], &windows),
            vec![
                LauncherRow::Window(2),
                LauncherRow::Window(1),
                LauncherRow::Window(0),
                LauncherRow::Window(3),
            ]
        );
    }

    fn window(id: u64, title: &str, class: &str) -> WindowEntry {
        WindowEntry {
            id,
            client_key: None,
            title: title.into(),
            class: class.into(),
            instance: class.to_lowercase(),
            tag: Some(0),
            tag_mask: 1,
            flags: Default::default(),
            monitor: 0,
            visible: true,
            on_selected_monitor: true,
            minimized: false,
        }
    }

    #[test]
    fn application_aliases_rank_below_literal_names_and_do_not_cross_fields() {
        let aliases = ["相册".to_string(), "alias two".to_string()];
        let gallery = AppCandidate {
            aliases: &aliases,
            ..app("gallery", "gallery", 0)
        };
        let score = |query: &str| SearchQuery::new(query).app_score(gallery.fields());
        assert!(score("相册").is_some());
        assert!(score("册alias").is_none());
        let named = app("real alias two", "real alias two", 0);
        assert!(score("alias two") < SearchQuery::new("alias two").app_score(named.fields()));
        assert_eq!(score(""), Some(MatchScore::Subsequence(0)));
        assert_eq!(score("gallery"), Some(MatchScore::Exact));
        assert!(score("gallery") > score("gall"));
        assert_eq!(score("alias"), score("lias"));
    }

    #[test]
    fn ranked_app_search_keeps_words_and_phrases_within_real_fields() {
        use LauncherRow::App;
        let apps = [
            AppCandidate {
                pin_order: Some(0),
                ..app("fox browser", "fox", 100)
            },
            app("fox browser edition start", "fox browser edition", 0),
        ];
        let search = |query| rank_rows(&parse_query(query), &apps, &[]);
        // A single abbreviation can only use letters from one field.
        for query in ["fxbr", "apps:fxbr", "收藏：fxbr"] {
            assert!(!search(query).contains(&App(0)), "{query}");
        }
        assert_eq!(search("fxbr"), [App(1)]);
        // A real phrase beats the same words split across the name and Exec.
        assert_eq!(search("apps:fox browser"), [App(1), App(0)]);
        assert_eq!(search(r#"apps:"fox browser""#), [App(1)]);
        assert_eq!(search("pinned:browser fox"), [App(0)]);
        assert_eq!(search("apps:browser"), [App(0), App(1)]);
    }

    #[test]
    fn app_fields_separate_display_labels_commands_and_individual_aliases() {
        let aliases = [
            "photo library".to_owned(),
            "相册".to_owned(),
            "beta".to_owned(),
        ];
        let apps = [
            AppCandidate {
                aliases: &aliases,
                ..app("café studio /opt/editor --open", "café studio", 3)
            },
            app("editor studio edit", "editor studio", 0),
            AppCandidate {
                desktop: false,
                ..app("editor", "editor", 10)
            },
        ];
        let search = |query| rank_rows(&parse_query(query), &apps, &[]);
        for query in [
            r#"apps: name:"Café Studio" alias:photo"#,
            "应用：名称：Cafe\u{301} 关键词：相册 状态：桌面",
            "apps: is:desktop -name:editor edt",
            "apps: “photo library” -is:path",
            "apps: alias:beta -name:beta",
            "应用：别名：相册 －状态：命令",
            "apps: \"/opt/editor --open\"",
        ] {
            assert_eq!(search(query), [LauncherRow::App(0)], "{query}");
        }
        assert_eq!(
            search("apps: name:editor is:desktop -alias:beta"),
            [LauncherRow::App(1)]
        );
        assert_eq!(
            search("应用：状态：命令 名称：editor"),
            [LauncherRow::App(2)]
        );
        for query in [
            "apps: name:photo",
            "apps: alias:editor",
            "apps: \"studio /opt\"",
            "apps: \"library 相册\"",
            "apps: is:desktop is:path",
            "apps: -is:des",
            "apps: alias:",
            "apps: name:“café",
            "apps: -",
        ] {
            assert!(search(query).is_empty(), "{query}");
        }
    }

    #[test]
    fn app_conditions_precede_the_limit_and_preserve_manual_pin_order() {
        let mut apps = vec![app("studio", "studio", 20); MAX_RESULTS + 2];
        apps[0].pin_order = Some(1);
        apps[MAX_RESULTS].pin_order = Some(0);
        apps[MAX_RESULTS + 1].desktop = false;
        let search = |query| rank_rows(&parse_query(query), &apps, &[]);
        assert_eq!(search("apps:is:path"), [LauncherRow::App(MAX_RESULTS + 1)]);
        assert_eq!(
            search("apps: is:pinned"),
            [LauncherRow::App(0), LauncherRow::App(MAX_RESULTS)]
        );
        assert_eq!(
            search("收藏：状态：桌面 -name:beta"),
            [LauncherRow::App(MAX_RESULTS), LauncherRow::App(0)]
        );
        assert!(search("pinned:-is:pinned").is_empty());
        assert_eq!(search("apps:is:unpinned").len(), MAX_RESULTS);
    }

    #[test]
    fn only_explicit_app_scopes_interpret_app_conditions() {
        let apps = [app("is:path", "is:path", 0), app("url:demo", "url:demo", 0)];
        for query in ["is:path", "apps:\"is:path\""] {
            assert_eq!(
                rank_rows(&parse_query(query), &apps, &[])[0],
                LauncherRow::App(0)
            );
        }
        assert_eq!(
            rank_rows(&parse_query("apps:url:demo"), &apps, &[]),
            [LauncherRow::App(1)]
        );
        assert!(rank_rows(&parse_query("apps:is:path"), &apps, &[]).is_empty());
    }

    #[test]
    fn launcher_only_reads_preferences_needed_to_rank_matching_apps() {
        let aliases = ["画板".to_owned()];
        let apps = [
            app("editor", "editor", 8),
            AppCandidate {
                aliases: &aliases,
                pin_order: Some(0),
                ..app("paint", "paint", 0)
            },
            app("terminal", "terminal", 3),
        ];
        for (query, pins, history) in [
            ("apps:missing", 0, 0),
            ("apps:name:missing", 0, 0),
            ("apps:is:path", 0, 0),
            ("apps:alias:画板 is:unpinned", 1, 0),
            ("apps:is:pinned", 3, 1),
            ("应用：画板 paint", 1, 1),
            ("pinned:画板", 3, 0),
            ("windows:paint", 0, 0),
            ("apps:", 3, 3),
        ] {
            let mode = parse_query(query);
            let pin_reads = std::cell::Cell::new(0);
            let history_reads = std::cell::Cell::new(0);
            let rows = rank_rows_with_controls(
                &mode,
                &apps,
                LauncherSources::default(),
                AppCandidate::fields,
                |app| {
                    pin_reads.set(pin_reads.get() + 1);
                    app.pin_order
                },
                |app| {
                    history_reads.set(history_reads.get() + 1);
                    app.usage
                },
            );
            assert_eq!(rows, rank_rows(&mode, &apps, &[]), "{query}");
            assert_eq!(
                (pin_reads.get(), history_reads.get()),
                (pins, history),
                "{query}"
            );
        }
    }

    #[test]
    fn pinned_search_uses_manual_order_before_the_result_limit() {
        let mut apps = vec![app("paint", "paint", 0); MAX_RESULTS + 5];
        for (slot, app) in apps.iter_mut().rev().enumerate() {
            app.pin_order = Some(slot);
        }
        let expected: Vec<_> = (0..apps.len())
            .rev()
            .take(MAX_RESULTS)
            .map(LauncherRow::App)
            .collect();
        assert_eq!(
            rank_rows(&parse_query("pinned:paint"), &apps, &[]),
            expected
        );
    }

    fn app<'a>(search: &'a str, sort_key: &'a str, usage: u32) -> AppCandidate<'a> {
        AppCandidate {
            search,
            aliases: &[],
            sort_key,
            usage,
            pin_order: None,
            desktop: true,
        }
    }

    #[test]
    fn launcher_pins_break_app_ties_after_relevance_and_before_truncation() {
        let windows = [window(1, "editor", "")];
        let apps = [
            app("editor", "editor", 100),
            AppCandidate {
                pin_order: Some(0),
                ..app("text editor", "text editor", 0)
            },
        ];
        assert_eq!(
            rank_rows(&parse_query(""), &apps, &windows),
            [LauncherRow::App(1), LauncherRow::App(0)]
        );
        assert_eq!(
            rank_rows(&parse_query("editor"), &apps, &windows),
            [
                LauncherRow::Window(0),
                LauncherRow::App(0),
                LauncherRow::App(1)
            ]
        );
        for prefix in ["Pinned:", "favorites:", "收藏：", "固定："] {
            let mode = parse_query(&format!("{prefix} Editor"));
            assert_eq!(mode, QueryMode::Pinned("editor".into()));
            assert_eq!(rank_rows(&mode, &apps, &windows), [LauncherRow::App(1)]);
        }
        let mut many: Vec<_> = (0..MAX_RESULTS)
            .map(|_| app("editor", "editor", 100))
            .collect();
        many.push(AppCandidate {
            pin_order: Some(0),
            ..app("editor", "editor", 0)
        });
        assert_eq!(
            rank_rows(&parse_query("apps:editor"), &many, &[])[0],
            LauncherRow::App(MAX_RESULTS)
        );
        assert_eq!(
            rank_rows(&parse_query("pinned:"), &many, &[]),
            [LauncherRow::App(MAX_RESULTS)]
        );
    }

    #[test]
    fn empty_search_prefers_desktop_apps_after_usage_but_keeps_path_searchable() {
        let apps = [
            AppCandidate {
                desktop: false,
                ..app("aaa-tool", "aaa-tool", 0)
            },
            app("browser", "browser", 0),
            AppCandidate {
                desktop: false,
                ..app("used-tool", "used-tool", 10)
            },
        ];
        assert_eq!(
            rank_rows(&parse_query(""), &apps, &[]),
            [
                LauncherRow::App(2),
                LauncherRow::App(1),
                LauncherRow::App(0)
            ]
        );
        assert_eq!(
            rank_rows(&parse_query("aaa"), &apps, &[]).first(),
            Some(&LauncherRow::App(0))
        );
        assert_eq!(
            rank_rows(&parse_query("apps:"), &apps, &[]),
            [
                LauncherRow::App(2),
                LauncherRow::App(0),
                LauncherRow::App(1)
            ]
        );
    }

    #[test]
    fn all_terms_match_within_one_result_in_any_order() {
        let mut entry = window(1, "GitHub", "FireFox");
        entry.instance = "工作".into();
        let windows = [entry, window(2, "GitHub", "Chromium")];
        for text in [
            "/GitHub Firefox",
            "/fireFOX  github",
            "工作　GitHub  Firefox",
        ] {
            assert_eq!(
                rank_rows(&parse_query(text), &[], &windows),
                [LauncherRow::Window(0)]
            );
        }
        assert!(rank_rows(&parse_query("/firefox chromium"), &[], &windows).is_empty());
        let aliases = ["图片".into(), "编辑器".into()];
        let apps = [AppCandidate {
            aliases: &aliases,
            ..app("gallery", "gallery", 0)
        }];
        assert_eq!(
            rank_rows(&parse_query("编辑器 图片 Gallery"), &apps, &[]),
            [LauncherRow::App(0)]
        );
        assert!(rank_rows(&parse_query("片编 gallery"), &apps, &[]).is_empty());
    }

    #[test]
    fn whole_phrases_outrank_separate_terms_then_subsequences_across_row_kinds() {
        let aliases = ["studio visual".into()];
        let apps = [
            app("visual studio code", "visual studio code", 999),
            AppCandidate {
                aliases: &aliases,
                ..app("editor", "editor", 0)
            },
            app("studio visual", "studio visual", 0),
        ];
        let windows = [
            window(1, "st-udio vi-sual", ""),
            window(2, "Visual", "Studio"),
        ];
        assert_eq!(
            rank_rows(&parse_query("studio visual"), &apps, &windows),
            [
                LauncherRow::App(2),
                LauncherRow::App(1),
                LauncherRow::Window(1),
                LauncherRow::App(0),
                LauncherRow::Window(0)
            ]
        );
    }

    #[test]
    fn successive_result_batches_preserve_late_winners_and_catalog_ties() {
        for count in [0, MAX_RESULTS - 1, MAX_RESULTS * 2, MAX_RESULTS * 12 + 1] {
            // Ordered, reverse ordered, tied and mixed ranks exercise both
            // immediate rejection and repeated replacement of the cutoff.
            for mode in 0..4 {
                let candidates = (0..count).map(|index| {
                    let rank = match mode {
                        0 => index,
                        1 => count - index,
                        2 => 0,
                        _ => index * 37 % 17,
                    };
                    (rank, index)
                });
                let mut expected: Vec<_> = candidates.clone().collect();
                expected.sort_by_key(|&(rank, _)| rank);
                expected.truncate(MAX_RESULTS);
                assert_eq!(
                    best_matches(candidates),
                    expected,
                    "{count} rows, mode {mode}"
                );
            }
        }
    }

    #[test]
    fn bounded_ranking_matches_a_full_stable_sort_at_the_cutoff() {
        let apps: Vec<_> = (0..MAX_RESULTS * 4)
            .map(|i| {
                let name = ["zeta", "alpha", "beta"][i % 3];
                app("editor", name, (i % 5) as u32)
            })
            .collect();
        let mut sorted: Vec<_> = (0..apps.len()).collect();
        sorted.sort_by_key(|&i| (Reverse(apps[i].usage), apps[i].sort_key));
        let mut windows = vec![window(1, "editor", ""); MAX_RESULTS * 2];
        // The strongest match arrives last. All other matching windows
        // tie and must keep the caller's order across the cutoff.
        windows.push(window(2, "ditor", ""));
        assert_eq!(
            rank_rows(&parse_query("/"), &apps, &windows),
            (0..MAX_RESULTS)
                .map(LauncherRow::Window)
                .collect::<Vec<_>>()
        );
        let mut expected = vec![LauncherRow::Window(windows.len() - 1)];
        expected.extend((0..MAX_RESULTS - 1).map(LauncherRow::Window));
        assert_eq!(rank_rows(&parse_query("ditor"), &apps, &windows), expected);

        let windows = &windows[..12];
        let mut expected: Vec<_> = (0..windows.len()).map(LauncherRow::Window).collect();
        expected.extend(
            sorted
                .into_iter()
                .take(MAX_RESULTS - windows.len())
                .map(LauncherRow::App),
        );
        assert_eq!(rank_rows(&parse_query("editor"), &apps, windows), expected);
    }

    #[test]
    fn mandatory_window_filters_apply_before_the_mru_cutoff() {
        let mut windows: Vec<_> = (0..MAX_RESULTS * 4)
            .map(|i| {
                let mut entry = window(i as u64, "open report", "editor");
                entry.tag_mask = if i % 3 == 0 { 3 } else { 1 };
                entry
            })
            .collect();
        let last = windows.len() - 1;
        windows[last].title = "report".into();
        windows[last].tag_mask = 3;
        let mut expected: Vec<_> = (0..MAX_RESULTS)
            .map(|i| LauncherRow::Window(i * 3))
            .collect();
        for query in [
            "/tag:=1,2",
            r#"/"report" -is:sticky tag:=2,1"#,
            "/class:editor tag:2",
        ] {
            assert_eq!(
                rank_rows(&parse_query(query), &[], &windows),
                expected,
                "{query}"
            );
        }
        assert!(rank_rows(&parse_query("/-tag:=1,"), &[], &windows).is_empty());
        expected.pop();
        expected.insert(0, LauncherRow::Window(last));
        assert_eq!(
            rank_rows(&parse_query("/tag:2 report"), &[], &windows),
            expected
        );
    }

    #[test]
    fn window_scores_match_fully_normalized_fields_even_with_strict_filters() {
        for (title, class, instance) in [
            ("report 007", "editor", "work"),
            ("REPORT 007", "Editor", "Work"),
            ("Re\u{301}sume\u{301}", "Key", "İ"),
            ("项目 📌", "编辑器", ""),
            ("ΟΣ", "", "Σ"),
        ] {
            let mut entry = window(1, title, class);
            entry.instance = instance.into();
            let keys = [title, class, instance].map(lowercase_key);
            for phrase in [
                "report",
                "007",
                "editor work",
                "résumé",
                "key",
                "i\u{307}",
                "项目",
                "ος",
                "σ",
                "miss",
            ] {
                let query = SearchQuery::new(phrase);
                let (_, filter) = WindowFilter::ranked("-title:unrelated").unwrap();
                assert_eq!(
                    query.window_score(&entry, &filter),
                    query.score(keys.iter().map(String::as_str), &[]),
                    "{entry:?} {phrase:?}"
                );
            }
        }
    }

    #[test]
    fn an_empty_query_lists_applications_only() {
        // The launcher's promise is that the top row is one Enter from the
        // application you use most; a window list on top of it would take
        // that away.
        let rows = rank_rows(
            &parse_query(""),
            &[app("firefox", "firefox", 0)],
            &[window(1, "GitHub", "firefox")],
        );
        assert_eq!(rows, [LauncherRow::App(0)]);
    }

    #[test]
    fn typing_brings_the_open_windows_in() {
        let rows = rank_rows(
            &parse_query("fire"),
            &[app("firefox", "firefox", 0)],
            &[window(1, "GitHub", "firefox")],
        );
        // Both match `fire` equally well through their class, and the window
        // wins the tie: focusing what exists is one keystroke to undo.
        assert_eq!(rows, [LauncherRow::Window(0), LauncherRow::App(0)]);
    }

    #[test]
    fn what_was_typed_still_decides_across_both_kinds() {
        // The application matches at position 0, the window only as a
        // subsequence; a worse-matching window must not jump the queue.
        let rows = rank_rows(
            &parse_query("gimp"),
            &[app("gimp image editor", "gimp", 0)],
            &[window(1, "graphics import", "xterm")],
        );
        assert_eq!(rows.first(), Some(&LauncherRow::App(0)));
    }

    #[test]
    fn equal_matches_and_usage_borrow_the_precomputed_name_sort_key() {
        let apps = [
            app("editor", "zeta editor", 0),
            app("editor", "alpha editor", 0),
        ];
        assert_eq!(
            rank_rows(&parse_query("editor"), &apps, &[]),
            [LauncherRow::App(1), LauncherRow::App(0)]
        );
    }

    #[test]
    fn a_window_matches_by_class_and_never_across_two_fields() {
        let entry = window(1, "GitHub", "firefox");
        assert!(
            SearchQuery::new("firefox")
                .window_score(&entry, &WindowFilter::default())
                .is_some(),
            "class"
        );
        assert!(
            SearchQuery::new("github")
                .window_score(&entry, &WindowFilter::default())
                .is_some(),
            "title"
        );
        // Concatenating the fields into one haystack would invent this match.
        assert!(
            SearchQuery::new("foxgithub")
                .window_score(&entry, &WindowFilter::default())
                .is_none()
        );
    }

    #[test]
    fn named_window_scopes_combine_fields_and_text_without_matching_other_providers() {
        let mut target = window(2, "项目 README · Docs", "Firefox");
        target.instance = "WorkProfile".into();
        let windows = [
            window(1, "Firefox WorkProfile 项目 README · Docs", "Editor"),
            target,
            window(3, "项目 README · Docs", "Firefox"),
        ];
        let apps = [app("firefox", "firefox", 30)];
        for prefix in ["/", "windows:", "Window：", "窗口："] {
            let mode = parse_query(&format!(
                "{prefix} docs 类名：FireFox 实例:WORK 标题：项目 README"
            ));
            assert_eq!(rank_rows(&mode, &apps, &windows), [LauncherRow::Window(1)]);
            assert_eq!(parse_query(prefix), QueryMode::Windows(String::new()));
        }
        for query in [
            "/title:firefox class:firefox",
            "/title:readme instance:work title:editor",
            "/class:ffx",
            "/class:",
            "/class:firefox title:",
        ] {
            assert!(
                rank_rows(&parse_query(query), &apps, &windows).is_empty(),
                "{query}"
            );
        }
    }

    #[test]
    fn quoted_window_terms_and_exclusions_refine_ranked_search() {
        use LauncherRow::Window;
        let windows = [
            window(1, "Build report — draft", "Editor"),
            window(2, "Build report", "Editor"),
            window(3, "Build annual report", "Editor"),
            window(4, "Build", "Report"),
            window(5, "Build report", "Report Viewer"),
        ];
        let results = |q| rank_rows(&parse_query(q), &[], &windows);
        assert_eq!(results(r#"/"Build Report" -draft"#), [Window(1), Window(4)]);
        assert_eq!(
            results("窗口：标题：“BUILD REPORT” －类名：viewer -draft"),
            [Window(1)]
        );
        assert_eq!(
            results(r#"windows: edtr -"report — draft" -annual"#),
            [Window(1)]
        );
        // A literal exclusion never discards a scattered fuzzy match.
        assert_eq!(results(r#"/class:"Report Viewer" -bldrpt"#), [Window(4)]);
        for query in [
            r#"/"Build report"#,
            "/-title:",
            "/-is:typo",
            "/-tag:0",
            "/-screen:-1",
            "/-screen:2147483648",
            r#"/-instance:"""#,
        ] {
            assert!(results(query).is_empty(), "{query}");
        }
    }

    #[test]
    fn window_location_filters_match_all_tags_and_the_reveal_screen() {
        let windows = [
            WindowEntry {
                tag_mask: 0b101,
                ..window(1, "Work", "Editor")
            },
            WindowEntry {
                monitor: 4,
                on_selected_monitor: false,
                tag: Some(2),
                tag_mask: 0b100,
                visible: false,
                minimized: true,
                ..window(2, "Work", "Browser")
            },
            WindowEntry {
                tag: None,
                tag_mask: 0b111,
                ..window(3, "Notes", "Sticky")
            },
            WindowEntry {
                visible: false,
                tag_mask: 0b010,
                tag: Some(1),
                ..window(4, "Off tag", "Browser")
            },
        ];
        let results = |q| rank_rows(&parse_query(q), &[], &windows);
        use LauncherRow::Window;
        assert_eq!(results("/tag:3"), [Window(0), Window(1), Window(2)]);
        assert_eq!(results("/tag:1 tag:3 is:visible"), [Window(0), Window(2)]);
        assert_eq!(
            results("窗口：屏幕：其他 工作区：3 状态：最小化"),
            [Window(1)]
        );
        assert_eq!(
            results("/screen:4 is:minimized class:brow work"),
            [Window(1)]
        );
        assert_eq!(results("/is:hidden"), [Window(1), Window(3)]);
        assert_eq!(results("/screen:current is:hidden"), [Window(3)]);
        assert_eq!(results("/screen:0 is:sticky"), [Window(2)]);
        assert_eq!(results("/is:hidden -is:minimized"), [Window(3)]);
        assert_eq!(results("/-tag:3"), [Window(3)]);
        assert_eq!(results("/-screen:current"), [Window(1)]);
        assert_eq!(results("/-screen:4 -is:hidden -is:sticky"), [Window(0)]);
        assert_eq!(results("窗口：-屏幕：其他 -状态：可见"), [Window(3)]);
        assert_eq!(results("窗口:屏幕:当前 标签:3 标题:Work"), [Window(0)]);
        for q in [
            "/tag:0",
            "/tag:32",
            "/tag:999999999999999",
            "/tag:4",
            "/screen:-1",
            "/screen:",
            "/is:no",
            "/is:minimized is:visible",
        ] {
            assert!(results(q).is_empty(), "{q}");
        }
    }

    #[test]
    fn window_location_shortcuts_are_literal_outside_window_search() {
        let windows = [window(1, "screen:4 -draft", "Editor")];
        for mode in [parse_query("-draft"), QueryMode::Restore("-draft".into())] {
            assert_eq!(rank_rows(&mode, &[], &windows), [LauncherRow::Window(0)]);
        }
        assert!(rank_rows(&parse_query("/-draft"), &[], &windows).is_empty());
        assert!(rank_rows(&parse_query("/screen:4"), &[], &windows).is_empty());
        for mode in [
            parse_query("screen:4"),
            QueryMode::Restore("screen:4".into()),
        ] {
            assert_eq!(rank_rows(&mode, &[], &windows), [LauncherRow::Window(0)]);
        }
    }

    #[test]
    fn window_constraints_precede_the_cutoff_and_keep_mru_order() {
        let mut windows = vec![window(1, "post", "Editor"); MAX_RESULTS];
        windows.extend([
            window(2, "https://jwm", "browser"),
            window(3, "jwm", "Browser"),
        ]);
        assert_eq!(
            rank_rows(&parse_query("/-class:editor"), &[], &windows),
            [
                LauncherRow::Window(MAX_RESULTS),
                LauncherRow::Window(MAX_RESULTS + 1)
            ]
        );
        assert_eq!(
            rank_rows(&parse_query("/CLASS:browser"), &[], &windows),
            [
                LauncherRow::Window(MAX_RESULTS),
                LauncherRow::Window(MAX_RESULTS + 1)
            ]
        );
        assert_eq!(
            rank_rows(
                &parse_query("windows:class:browser https://jwm"),
                &[],
                &windows
            ),
            [LauncherRow::Window(MAX_RESULTS)]
        );
    }

    #[test]
    fn equally_matching_windows_keep_the_order_they_were_given() {
        // The caller hands them over most-recently-focused first.
        let windows = [
            window(7, "one", "term"),
            window(8, "two", "term"),
            window(9, "three", "term"),
        ];
        let rows = rank_rows(&parse_query("term"), &[], &windows);
        assert_eq!(
            rows,
            [
                LauncherRow::Window(0),
                LauncherRow::Window(1),
                LauncherRow::Window(2)
            ]
        );
    }

    #[test]
    fn a_leading_slash_asks_for_windows_and_nothing_else() {
        let apps = [app("firefox", "firefox", 99)];
        let windows = [window(1, "GitHub", "firefox")];
        // Even with nothing after it: that is the on-demand window list.
        assert_eq!(parse_query("/"), QueryMode::Windows(String::new()));
        assert_eq!(
            rank_rows(&parse_query("/"), &apps, &windows),
            [LauncherRow::Window(0)]
        );
        assert_eq!(
            rank_rows(&parse_query("/git"), &apps, &windows),
            [LauncherRow::Window(0)]
        );
        assert!(rank_rows(&parse_query("/zzz"), &apps, &windows).is_empty());
    }

    #[test]
    fn the_slash_prefix_and_the_calculator_cannot_fight() {
        // `evaluate` parses nothing that starts with an operator, so a
        // leading slash is always a window filter.
        assert_eq!(parse_query("/1+1"), QueryMode::Windows("1+1".into()));
        assert!(matches!(parse_query("1920*0.6"), QueryMode::Answer(_)));
        // Arithmetic replaces the list entirely: no window, no application.
        assert!(
            rank_rows(
                &parse_query("1+1"),
                &[app("firefox", "firefox", 0)],
                &[window(1, "GitHub", "firefox")]
            )
            .is_empty()
        );
    }

    #[test]
    fn a_row_says_where_the_window_is_only_when_it_is_not_here() {
        let here = window(1, "GitHub", "firefox");
        let row = window_row(&here);
        assert!(row.contains("GitHub") && row.contains("firefox"));
        assert!(
            !row.contains('['),
            "a visible window needs no location: {row}"
        );

        let elsewhere = WindowEntry {
            visible: false,
            tag: Some(3),
            ..here.clone()
        };
        assert!(
            window_row(&elsewhere).contains("tag 4"),
            "tags are 1-based on screen"
        );
        let multiple = WindowEntry {
            tag_mask: 0b1110_1000,
            ..elsewhere
        };
        assert!(window_row(&multiple).contains("[tags 4, 6–8]"));
        assert_eq!(multiple.workspace_label(), "Workspaces 4, 6–8");
        assert_eq!(workspace_list("tag", 0, u32::MAX), "tags 1–32");

        let hidden = WindowEntry {
            visible: false,
            minimized: true,
            ..here.clone()
        };
        let row = window_row(&hidden);
        assert!(row.contains("minimised") && !row.contains("tag"));

        // Sticky: on every tag, so there is no one tag to name.
        let sticky = WindowEntry {
            visible: false,
            tag: None,
            ..here.clone()
        };
        assert!(window_row(&sticky).contains("hidden"));
    }

    #[test]
    fn a_row_does_not_repeat_the_class_the_title_already_says() {
        let entry = window(1, "Firefox — GitHub", "Firefox");
        let row = window_row(&entry);
        assert_eq!(row.matches("Firefox").count(), 1, "{row}");
    }

    #[test]
    fn path_titles_keep_the_filename_and_neighboring_directory_first() {
        let parent = format!("/home/shared/{}/results", "folder/".repeat(90));
        let path = format!("{parent}/report-1.txt");
        let entry = window(1, &path, "Editor");
        let row = window_row(&entry);
        assert!(row.starts_with(&format!("{WINDOW_ROW_GLYPH}report-1.txt · …")));
        assert!(row.contains("/results"));
        assert_ne!(
            row,
            window_row(&window(2, &format!("{parent}/report-2.txt"), "Editor"))
        );
        assert_eq!(entry.title, path);
        assert_eq!(window_heading("~/work/draft", 48), "draft · ~/work");
        assert_eq!(window_heading("~/work/draft", 14), "draft · ~/work");
        for title in [
            "/",
            "~/project",
            "/tmp/folder/",
            "Editor · /home/note",
            "https://example.test/guide",
        ] {
            assert_eq!(window_heading(title, 48), title);
        }
    }

    #[test]
    fn clean_row_fields_borrow_and_controls_never_expose_outer_whitespace() {
        use std::borrow::Cow;
        assert!(matches!(one_line("  系统 🪟  "), Cow::Borrowed("系统 🪟")));
        assert!(matches!(ellipsize("系统 🪟", 4), Cow::Borrowed("系统 🪟")));
        assert!(matches!(ellipsize("Session", 8), Cow::Borrowed("Session")));
        assert_eq!(ellipsize("hello", 0), "");
        let original = "\u{2067} \0\n开\u{202e}始\u{2029}测试\t \u{2069}";
        assert_eq!(one_line(original), "开始 测试");
        assert_eq!(one_line("\u{2066}\t\u{2069}"), "");
        assert_eq!(one_line("x\t\u{2028}\u{0080}y"), "x   y");
        assert_eq!(one_line("\0 name\x7finfo\0"), "name info");
    }

    #[test]
    fn short_labels_stop_before_partial_emoji_accents_and_flags() {
        for glyph in ["👩🏽‍💻", "e\u{301}", "🇨🇳"] {
            let label = format!("Title {glyph} extra");
            for cut in 1..=glyph.chars().count() {
                assert_eq!(ellipsize(&label, 6 + cut), "Title …");
                assert_eq!(grapheme_tail(&label, 6 + cut - 1), " extra");
            }
        }
        let title = "e\u{301}\u{202e}ditor\u{2069}\u{2028}Draft";
        assert_eq!(one_line(title), "e\u{301}ditor Draft");
    }

    #[test]
    fn a_pathological_title_or_class_cannot_widen_the_card_without_limit() {
        // Both are the client's to set: the title comes from _NET_WM_NAME and
        // the class from WM_CLASS, of which the X server hands over up to a
        // kilobyte.
        for entry in [
            window(1, &"x".repeat(400), "term"),
            window(2, "short", &"y".repeat(400)),
        ] {
            let row = window_row(&entry);
            assert!(
                row.chars().count() < MAX_TITLE_CHARS + MAX_CLASS_CHARS + 16,
                "{} chars: {row}",
                row.chars().count()
            );
            assert!(row.contains('\u{2026}'));
        }
    }

    #[test]
    fn a_title_with_a_newline_in_it_stays_one_row() {
        // The panel's contract is one item per visual line — the compositor
        // divides the card by the item count to place the highlight — so a
        // two-line title would put the highlight on a different row than the
        // one Enter activates.
        let entry = window(1, "GitHub\nPull requests\r\tmore", "term");
        let row = window_row(&entry);
        assert_eq!(row.lines().count(), 1, "{row:?}");
        assert!(row.contains("GitHub Pull requests"));
    }

    #[test]
    fn a_window_on_the_other_screen_is_not_called_hidden() {
        // It is plainly visible over there; naming its tag would name the one
        // the user is already looking at, and calling a sticky window hidden
        // is simply false.
        let elsewhere = WindowEntry {
            on_selected_monitor: false,
            monitor: 1,
            ..window(1, "Firefox", "firefox")
        };
        let row = window_row(&elsewhere);
        assert!(row.contains("screen 1"), "{row}");
        assert!(!row.contains("tag") && !row.contains("hidden"));

        let off_tag = WindowEntry {
            visible: false,
            tag: Some(2),
            ..elsewhere.clone()
        };
        assert!(window_row(&off_tag).ends_with("[tag 3, screen 1]"));

        let minimised = WindowEntry {
            minimized: true,
            ..off_tag
        };
        assert!(window_row(&minimised).ends_with("[minimised, screen 1]"));
    }

    #[test]
    fn a_window_row_uses_only_widely_available_glyphs() {
        for entry in [
            window(1, "a", "b"),
            WindowEntry {
                visible: false,
                minimized: true,
                ..window(2, "c", "d")
            },
        ] {
            for ch in window_row(&entry)
                .chars()
                .filter(|ch| ('\u{f000}'..'\u{f900}').contains(ch))
            {
                assert!((ch as u32) < 0xf600, "{ch:?} is outside FontAwesome 4");
            }
        }
    }

    #[test]
    fn a_window_row_starts_with_the_shared_glyph_placeholder() {
        // The compositor strips exactly this prefix from the text of a row
        // whose real icon is on the GPU; both ends of that contract share the
        // one constant, and this pins them together.
        let row = window_row(&window(1, "GitHub", "firefox"));
        assert!(row.starts_with(WINDOW_ROW_GLYPH), "{row:?}");
    }

    #[test]
    fn an_absolute_icon_path_is_validated_without_touching_the_disk() {
        // The pure half of row-icon resolution: absolute paths never reach the
        // resolver's directory walk, so these answers are deterministic.
        assert_eq!(
            resolve_row_icon("/usr/share/pixmaps/app.png").as_deref(),
            Some("/usr/share/pixmaps/app.png")
        );
        assert_eq!(
            resolve_row_icon("  /opt/app/share/icon.webp  ").as_deref(),
            Some("/opt/app/share/icon.webp"),
            "desktop-entry values are trimmed"
        );
        // Nothing a renderer here can decode is offered — the row keeps its
        // text instead of a hole.
        assert_eq!(resolve_row_icon("/usr/share/pixmaps/app.svg"), None);
        assert_eq!(resolve_row_icon("/usr/share/pixmaps/app"), None);
        assert_eq!(resolve_row_icon("relative/icon.png"), None);
        assert_eq!(resolve_row_icon(""), None);
        assert_eq!(resolve_row_icon("   "), None);
    }

    #[test]
    fn a_blank_window_identity_resolves_to_no_icon() {
        assert_eq!(resolve_window_icon("", ""), None);
        assert_eq!(resolve_window_icon("  ", "  "), None);
    }

    #[test]
    fn fuzzy_matching() {
        assert!(fuzzy_score("visual studio code", "vsc").is_some());
        assert!(fuzzy_score("firefox", "zzz").is_none());
    }

    #[test]
    fn subsequence_scores_keep_unicode_byte_gap_semantics() {
        // No substring in these examples: penalties are UTF-8 byte gaps.
        assert_eq!(fuzzy_score("σxσxσ", "σσσ"), Some(298));
        assert_eq!(fuzzy_score("中x文", "中文"), Some(199));
        assert_eq!(fuzzy_score("🙂x🙂", "🙂🙂"), Some(199));
        assert_eq!(fuzzy_score("a中b", "ab"), Some(197));
        assert_eq!(fuzzy_score("σ🙂σ", "σσ"), Some(196));
        assert_eq!(fuzzy_score("σxσ", "σσσ"), None);
        assert_eq!(fuzzy_score(&"ab".repeat(128), &"a".repeat(247)), None);
    }

    #[test]
    fn ascii_subsequences_preserve_byte_gaps_and_match_order() {
        assert_eq!(fuzzy_score("中a🙂bσc", "abc"), Some(291));
        assert_eq!(fuzzy_score("中a🙂bσc", "acb"), None);
        assert_eq!(fuzzy_score("中a🙂bσc", "z"), None);
        assert_eq!(fuzzy_score("中a🙂bσc", "b"), Some(usize::MAX - 8));
        assert_eq!(
            fuzzy_score(&format!("a{}b", "🙂".repeat(30)), "ab"),
            Some(100)
        );
        assert_eq!(fuzzy_score("中ab🙂a", "aba"), Some(293));
        assert_eq!(fuzzy_score("中ab🙂a", "abaa"), None);
    }

    #[test]
    fn a_late_literal_beats_an_earlier_scattered_match() {
        for (field, needle) in [
            ("s-x-sxs", "sxs"),
            ("中x文·中文", "中文"),
            ("a🙂-b中a🙂b", "a🙂b"),
            ("🙂σ🙂末🙂🙂", "🙂🙂"),
        ] {
            let position = field.find(needle).unwrap();
            let score = usize::MAX - position;
            assert_eq!(fuzzy_score(field, needle), Some(score));
            let query = SearchQuery::new(needle);
            assert_eq!(
                query.score([field].into_iter(), &[]),
                Some(MatchScore::Literal(score))
            );
            assert_eq!(
                query.score(std::iter::empty(), &[field.to_owned()]),
                Some(MatchScore::Alias(score.min(usize::MAX - 1)))
            );
        }
    }

    #[test]
    fn optimized_subsequences_match_reference_utf8_scores() {
        fn reference(haystack: &str, needle: &str) -> Option<usize> {
            if needle.is_empty() {
                return Some(0);
            }
            if let Some(position) = haystack.find(needle) {
                return Some(usize::MAX - position);
            }
            let mut at = 0;
            let mut score = 0;
            for ch in needle.chars() {
                let relative = haystack[at..].find(ch)?;
                at += relative + ch.len_utf8();
                score = (score + 100usize.saturating_sub(relative)).min(9_999);
            }
            Some(score)
        }
        fn words(maximum: usize) -> Vec<String> {
            let mut result = vec![String::new()];
            let mut layer = vec![String::new()];
            for _ in 0..maximum {
                layer = layer
                    .iter()
                    .flat_map(|prefix| {
                        ['a', 'b', 'σ', '中', '🙂'].map(|ch| format!("{prefix}{ch}"))
                    })
                    .collect();
                result.extend(layer.iter().cloned());
            }
            result
        }
        for haystack in words(4) {
            for needle in words(3) {
                assert_eq!(
                    fuzzy_score(&haystack, &needle),
                    reference(&haystack, &needle),
                    "haystack={haystack:?}, needle={needle:?}"
                );
            }
        }
        for (haystack, needle) in [
            ("ab".repeat(128), "a".repeat(247)),
            ("σ🙂".repeat(128), "σ".repeat(247)),
            ("a中".repeat(256), "a".repeat(247)),
        ] {
            assert_eq!(
                fuzzy_score(&haystack, &needle),
                reference(&haystack, &needle)
            );
        }
    }

    #[test]
    fn a_terminal_application_is_given_a_terminal() {
        let term = vec!["alacritty".to_string(), "-e".to_string()];
        let htop = vec!["htop".to_string()];
        assert_eq!(
            launch_command(&term, &htop, true),
            ["alacritty", "-e", "htop"]
        );
        let terminator = vec!["terminator".to_string(), "-x".to_string()];
        let command_with_args = vec![
            "monitor".to_string(),
            "--interval".to_string(),
            "2".to_string(),
        ];
        assert_eq!(
            launch_command(&terminator, &command_with_args, true),
            ["terminator", "-x", "monitor", "--interval", "2"]
        );
        // A graphical application is spawned exactly as the desktop entry
        // asked, arguments and all.
        let editor = vec!["gedit".to_string(), "--new-window".to_string()];
        assert_eq!(launch_command(&term, &editor, false), editor);
        // Nothing to wrap it in: better the bare command than an argv that
        // starts with an empty program name.
        assert_eq!(launch_command(&[], &htop, true), htop);
        assert!(launch_command(&term, &[], true).is_empty());
    }

    #[test]
    fn arithmetic_respects_precedence_and_parentheses() {
        assert_eq!(evaluate("1+2*3"), Some(7.0));
        assert_eq!(evaluate("(1+2)*3"), Some(9.0));
        assert_eq!(evaluate("2^3^2"), Some(512.0), "^ associates to the right");
        assert_eq!(evaluate("10-2-3"), Some(5.0), "- associates to the left");
        assert_eq!(evaluate("-4+1"), Some(-3.0));
        assert_eq!(evaluate("7%4"), Some(3.0));
        assert_eq!(evaluate("1920 * 0.6"), Some(1152.0));
        assert_eq!(evaluate("=1+1"), Some(2.0), "a leading = is allowed");
    }

    #[test]
    fn percentages_are_explicit_and_reuse_expressions_steps_and_units() {
        for (query, expected) in [
            ("15% of 240", 36.),
            ("１５％　ＯＦＦ　２４０", 204.),
            ("15 % off(200 + 40) + 1", 205.),
            ("(5+10)% of 2^4", 2.4),
            ("sum(10% of 20, 5% of 40)", 4.),
            ("200% of 125", 250.),
            ("-25% of 80", -20.),
            ("100% off 1e308", 0.),
            ("pct(30, 200)", 15.),
            ("占比（３０，２００）", 15.),
            ("change(80,100)", 25.),
            ("变化率（１００，８０）", -20.),
            ("调整（２４０，－１５）", 204.),
            ("ADJUST(240,15)", 276.),
            ("100% of 1.7976931348623157e308", f64::MAX),
            ("50% of 1e308", 5e307),
            ("pct(1e308,1e308)", 100.),
            ("change(1e308,-1e308)", -200.),
            ("7%4", 3.),
            ("7 % (2+2)", 3.),
        ] {
            assert_eq!(evaluate(query), Some(expected), "{query}");
            assert_eq!(parse_for_panel(query).0, parse_query(query), "{query}");
        }
        assert_eq!(
            parse_query("25% of 2 h to min"),
            QueryMode::Conversion {
                value: 30.,
                unit: "min"
            }
        );
        let (answer, details) = parse_for_panel("15% off (200+40)");
        assert_eq!(answer, QueryMode::Answer(204.));
        assert_eq!(
            details.unwrap().lines,
            ["200 + 40 = 240", "15 % off 240 = 204"]
        );
    }

    #[test]
    fn incomplete_percentages_and_invalid_bases_cannot_activate() {
        for query in [
            "15%",
            "15% of",
            "15% off",
            "15% offtopic",
            "15% o 60",
            "15%of5",
            "200 + 10%",
            "101% off 12",
            "-1% off 12",
            "1%0",
            "pct(1,0)",
            "pct(1)",
            "pct(1,2,3)",
            "change(0,10)",
            "change(-1,10)",
            "adjust(1,)",
            "调整（，１５）",
            "200% of 1e308",
            "1e-300% of 1e-300",
            "pct(1e-300,1e300)",
            "pct(1e308,0.1)^0",
        ] {
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
            assert!(
                matches!(
                    parse_for_panel(&format!("={query}")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{query}"
            );
        }
        assert!(matches!(
            parse_query("apps:15% off 200"),
            QueryMode::Apps(_)
        ));
    }

    #[test]
    fn invalid_percentage_hints_use_the_parsed_operation_including_conversions() {
        for (query, hint) in [
            ("=change(0,10)", "positive starting value"),
            ("＝占比（３０，０）", "nonzero whole"),
            ("=adjust(240,)", "adjust(240, -15)"),
            ("=101% off 2 h to min", "0% to 100%"),
            ("=5% of (", "15% of 240"),
            ("=7%0", CALCULATOR_EXAMPLE),
        ] {
            let (QueryMode::CalculatorHint(message), None) = parse_for_panel(query) else {
                panic!("expected a non-actionable hint for {query}");
            };
            assert!(message.contains(hint), "{query}: {message}");
        }
    }

    #[test]
    fn functions_compose_with_power_signs_and_full_width_input() {
        for (query, expected) in [
            ("sqrt(3^2 + 4^2)", 5.0),
            ("＝ＳＱＲＴ（４９）", 7.0),
            ("平方根（８１）", 9.0),
            ("√(16) + ∛(-8)", 2.0),
            ("立方根(-27)", -3.0),
            ("abs (-2^2)", 4.0),
            ("-sqrt(9)^2", -9.0),
            ("(-sqrt(9))^2", 9.0),
            ("ABS(ceil(-3.7)) + floor(4.8)", 7.0),
            ("向上取整(-2.1) - 向下取整(-2.1)", 1.0),
            ("round(-2.5) + 四舍五入(1.5)", -1.0),
            ("绝对值（−３．５）", 3.5),
            ("2xround(1e-2 * 151)", 4.0),
            ("pi * 2", std::f64::consts::TAU),
            ("π^2 / PI", std::f64::consts::PI),
            ("＝圆周率", std::f64::consts::PI),
            ("=ＰＩ", std::f64::consts::PI),
        ] {
            assert_eq!(evaluate(query), Some(expected), "{query}");
            assert_eq!(parse_query(query), QueryMode::Answer(expected), "{query}");
        }
    }

    #[test]
    fn aggregates_accept_expressions_and_leave_minutes_available_as_units() {
        for (query, expected) in [
            ("max(2^3, min(10, 6), -2)", 8.0),
            ("＝平均值（１０，２０，３０）", 20.0),
            ("-MIN (-2, +4)^2", -4.0),
            ("2xＳｕＭ（.５，１Ｅ１，－２）", 17.0),
            ("最大(绝对值(-3), 最小值(10,4))", 4.0),
            ("合计(最小(5,3),总和(1,2),求和(3,4))", 13.0),
            ("avg(π, 3*pi)", std::f64::consts::TAU),
            ("sqrt(最大值(3^2,4^2))", 4.0),
        ] {
            assert_eq!(evaluate(query), Some(expected), "{query}");
            assert_eq!(parse_query(query), QueryMode::Answer(expected), "{query}");
        }
        for query in [
            "min(60, 30)min to s",
            "平均（２０，４０）分钟转秒",
            "30min to s",
        ] {
            assert_eq!(
                parse_query(query),
                QueryMode::Conversion {
                    value: 1800.0,
                    unit: "s"
                },
                "{query}"
            );
        }
    }

    #[test]
    fn malformed_lists_cannot_become_answers_or_partial_conversions() {
        for query in [
            "min()",
            "max(1)",
            "sum(1,)",
            "avg(,2)",
            "min(1,,3)",
            "max(1 2)",
            "sum(1;2)",
            "平均（1，，2）",
            "sum(1, 2",
            "1,2+3",
            "1,000 km to m",
            "sqrt(1,2)",
            "(1,2)",
            "min((1,2),3)",
            "min(1,2)3",
            "avg(1,2) extra",
            "sum(1,2),3 min to s",
            "sum(1,2m) to cm",
            "sum(1m,2m) to cm",
            "min(2,sqrt(-1))",
            "max(1,1/0)",
            "min(1,1e999)",
            "sum(1e308,1e308)^0",
        ] {
            assert_eq!(evaluate(query), None, "{query}");
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
            assert!(
                matches!(
                    parse_for_panel(&format!("={query}")),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{query}"
            );
        }
        for query in ["min", "SUM", "Minimum", "平均值", "Max (Editor)", "1,000"] {
            assert_eq!(
                parse_query(query),
                QueryMode::Search(query.to_lowercase()),
                "{query}"
            );
        }
        assert_eq!(
            parse_query("apps:avg(1,2)"),
            QueryMode::Apps("avg(1,2)".into())
        );
    }

    #[test]
    fn aggregates_handle_large_values_cancellation_and_the_expression_budget() {
        assert_eq!(evaluate("sum(1e16,1,-1e16)"), Some(1.0));
        assert_eq!(evaluate("avg(1e308,1e308)"), Some(1e308));
        assert_eq!(evaluate("avg(-1e308,1e308)"), Some(0.0));
        let exact = format!("sum({}1)", "1,".repeat(125));
        assert_eq!(exact.len(), MAX_EXPRESSION_CHARS);
        assert_eq!(evaluate(&exact), Some(126.0));
        assert_eq!(evaluate(&exact.replace("sum(", "sum( ")), None);
    }

    #[test]
    fn incomplete_functions_never_activate_a_partial_answer() {
        for query in [
            "sqrt",
            "sqrt(9",
            "sqrt()",
            "sqrt(-4)^0",
            "cbrt(1e309)",
            "abs(-1/0)",
            "round(1,2)",
            "floor(2)3",
            "2pi",
            "sqrt(9)foo",
            "√9",
            "pi()",
            "PIlot",
            "sqrt(9) m to kg",
            "平方根（４）米转",
        ] {
            assert_eq!(evaluate(query), None, "{query}");
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
            assert!(
                matches!(
                    parse_query(&format!("={query}")),
                    QueryMode::CalculatorHint(_)
                ),
                "{query}"
            );
        }
        for query in ["pi", "Π", "π", "圆周率", "Calculator (GTK)", "向上取整"] {
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
        }
        assert_eq!(
            parse_query("apps:sqrt(4)"),
            QueryMode::Apps("sqrt(4)".into())
        );
        let nested = |n| format!("{}1{}", "abs(".repeat(n), ")".repeat(n));
        assert_eq!(evaluate(&nested(51)), Some(1.0));
        assert_eq!(evaluate(&nested(52)), None);
    }

    #[test]
    fn powers_bind_before_unary_signs_on_either_side() {
        assert_eq!(evaluate("-2^2"), Some(-4.0));
        assert_eq!(evaluate("(-2)^2"), Some(4.0));
        assert_eq!(evaluate("2^-2"), Some(0.25));
        assert_eq!(evaluate("2^-2^2"), Some(0.0625));
        assert_eq!(evaluate("-2^2*3"), Some(-12.0));
        assert_eq!(evaluate("--2^2"), Some(4.0));
    }

    #[test]
    fn invalid_intermediates_cannot_be_hidden_by_a_zero_power() {
        assert_eq!(evaluate("(10^200*10^200)^0"), None);
        assert_eq!(evaluate("((-1)^0.5)^0"), None);
        assert_eq!(evaluate("(10^200/10^200)^0"), Some(1.0));
    }

    #[test]
    fn calculator_rejects_inputs_beyond_its_recursion_budget() {
        let exact = format!("{}10+4{}", "(".repeat(126), ")".repeat(126));
        assert_eq!(exact.chars().count(), MAX_EXPRESSION_CHARS);
        assert_eq!(evaluate(&exact), Some(14.0));

        let oversized = format!("{}10+4{}", "(".repeat(127), ")".repeat(127));
        assert_eq!(oversized.chars().count(), MAX_EXPRESSION_CHARS + 2);
        assert_eq!(evaluate(&oversized), None);
    }

    #[test]
    fn multiplication_alias_uses_the_same_query_mode_as_star() {
        assert_eq!(evaluate("2x3"), Some(6.0));
        assert_eq!(evaluate(".5x4"), Some(2.0));
        assert_eq!(parse_query("2x3"), QueryMode::Answer(6.0));
        assert_eq!(parse_query("2x3"), parse_query("2*3"));
    }

    #[test]
    fn calculator_handles_borrowed_numbers_and_longer_token_lists() {
        let query = "(1.5e2 + .5) / 2";
        assert!(matches!(math_text(query), std::borrow::Cow::Borrowed(_)));
        assert!(!tokenize(query).unwrap().0.spilled());
        assert_eq!(evaluate(query), Some(75.25));
        assert_eq!(evaluate("1e2\u{2009}+\t.5"), Some(100.5));
        assert_eq!(evaluate("1+2+3+4+5+6+7+8+9+10"), Some(55.0));
        for query in ["1e界+2", "1＋💡", "1.2.3 + 4", "1e- + 2", "３×３台"] {
            assert_eq!(evaluate(query), None, "{query}");
        }
    }

    #[test]
    fn calculator_accepts_ime_width_and_pasted_math_symbols() {
        for (query, expected) in [
            ("＝（１２＋３）×２", 30.0),
            ("４．５　÷　１．５", 3.0),
            ("２ｘ３", 6.0),
            ("１０％３", 1.0),
            ("２＾−３", 0.125),
            ("１Ｅ−３＊２", 0.002),
        ] {
            assert_eq!(parse_query(query), QueryMode::Answer(expected), "{query}");
        }
        assert_eq!(evaluate("８÷０"), None);
        for query in ["４２", "１Ｅ−３", "ＧＴＫ＋", "設定×検索", "（１＋２"] {
            assert_eq!(
                parse_query(query),
                QueryMode::Search(query.to_lowercase()),
                "{query}"
            );
        }
        assert_eq!(
            parse_query("/１２＋３"),
            QueryMode::Windows("１２＋３".to_string())
        );
    }

    #[test]
    fn scientific_operands_accept_signed_exponents_and_decimal_mantissas() {
        for (query, expected) in [
            ("1e3+2", 1002.0),
            ("1E+3+2", 1002.0),
            ("1e-3*2", 0.002),
            (".5e+2/2", 25.0),
            ("1.25E-2*4", 0.05),
            ("1.e2+1", 101.0),
            ("-2e-2+1", 0.98),
            ("0.0e-325+1", 1.0),
            ("5e-324*1", f64::from_bits(1)),
        ] {
            assert_eq!(evaluate(query), Some(expected), "{query}");
        }
        let answer = format_result(evaluate("1/100000000000").unwrap());
        assert_eq!(answer, "1e-11");
        assert_eq!(evaluate(&format!("{answer}*2")), Some(2e-11));
        assert_eq!(parse_query("1e-11*2"), QueryMode::Answer(2e-11));
    }

    #[test]
    fn scientific_syntax_does_not_capture_numbers_or_application_searches() {
        for query in [
            "1e3",
            "1e+3",
            "1e-3",
            "42",
            "1.25",
            "firefox",
            "xterm",
            "gtk+",
            "re-search",
            "",
            "   ",
        ] {
            assert_eq!(evaluate(query), None, "{query}");
            assert_eq!(
                parse_query(query),
                QueryMode::Search(query.trim().to_lowercase()),
                "{query}"
            );
        }
        for query in [
            "1e+",
            "1e-*2",
            "1e*2",
            "1e++2",
            "1e--2",
            "1e2.3+1",
            "1ee2+1",
            ".e2+1",
            "1..2e3+1",
            "1e999*0",
            "1e-325+0",
            ".1E-324+1",
        ] {
            assert_eq!(evaluate(query), None, "{query}");
        }
    }

    #[test]
    fn a_query_without_an_operator_is_not_arithmetic() {
        // Otherwise every application name that happens to be a number would
        // vanish behind a calculator row.
        assert_eq!(evaluate("42"), None);
        assert_eq!(evaluate("firefox"), None);
        assert_eq!(evaluate(""), None);
        assert_eq!(evaluate("   "), None);
    }

    #[test]
    fn an_application_name_that_contains_an_operator_is_still_not_arithmetic() {
        assert_eq!(evaluate("gtk+"), None);
        assert_eq!(evaluate("c++"), None);
        assert_eq!(evaluate("re-search"), None);
        assert_eq!(evaluate("2+"), None);
        assert_eq!(evaluate("(1+2"), None);
        assert_eq!(evaluate("1+2)"), None);
    }

    #[test]
    fn division_by_zero_answers_nothing_rather_than_infinity() {
        assert_eq!(evaluate("1/0"), None);
        assert_eq!(evaluate("1%0"), None);
        assert_eq!(evaluate("0/0"), None);
    }

    #[test]
    fn results_are_shown_the_way_a_person_would_write_them() {
        assert_eq!(format_result(7.0), "7");
        assert_eq!(format_result(-3.0), "-3");
        assert_eq!(format_result(1152.0), "1152");
        assert_eq!(format_result(2.5), "2.5");
        // Binary floating point's answer to 0.1+0.2 is correct and useless.
        assert_eq!(format_result(evaluate("0.1+0.2").expect("value")), "0.3");
        assert_eq!(
            format_result(evaluate("10/3").expect("value")),
            "3.3333333333"
        );
    }

    #[test]
    fn tiny_calculator_answers_keep_their_nonzero_magnitude() {
        assert_eq!(
            format_result(evaluate("1/100000000000").expect("value")),
            "1e-11"
        );
        assert_eq!(format_result(-2.5e-20), "-2.5e-20");
        assert_eq!(format_result(1e-10), "0.0000000001");
        assert_eq!(format_result(0.0), "0");
    }

    /// A managed bar (DOCK) or desktop icon layer (DESKTOP) carries every
    /// tag bit, so without the chrome check it got a row that focused the
    /// panel. Only real windows are listed.
    #[test]
    fn window_rows_leave_out_managed_docks_and_desktop_windows() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let monitor = jwm
            .state
            .sel_mon
            .expect("the output became the selected monitor");
        for (raw, dock, desktop) in [
            (0x6a01_u64, true, false),
            (0x6a02, false, true),
            (0x6a03, false, false),
        ] {
            let mut client = WMClient::new(WindowId::from_raw(raw));
            client.mon = Some(monitor);
            client.name = format!("window-{raw:x}");
            client.state.is_dock = dock;
            client.state.is_desktop = desktop;
            if dock || desktop {
                client.state.is_floating = true;
                client.state.never_focus = true;
                client.state.tags = u32::MAX;
            } else {
                client.state.tags = 0b1;
            }
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }

        let rows: Vec<u64> = jwm
            .launcher_window_snapshot()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(rows, vec![0x6a03]);
    }
}

#[cfg(test)]
mod calculation_detail_tests {
    use super::*;

    fn calculation_details(query: &str) -> Option<CalculationDetails> {
        let (mode, details) = parse_for_panel(query);
        assert_eq!(mode, parse_query(query));
        details
    }

    #[test]
    fn steps_follow_actual_precedence_and_parentheses() {
        assert_eq!(
            calculation_details("2 + 3 * 4").unwrap().lines,
            ["3 × 4 = 12", "2 + 12 = 14"]
        );
        assert_eq!(
            calculation_details("(2 + 3) * 4").unwrap().lines,
            ["2 + 3 = 5", "5 × 4 = 20"]
        );
        assert_eq!(
            calculation_details("2^3^2").unwrap().lines,
            ["3 ^ 2 = 9", "2 ^ 9 = 512"]
        );
        assert_eq!(calculation_details("1/4").unwrap().lines, ["1 ÷ 4 = 0.25"]);
    }

    #[test]
    fn function_details_use_the_actual_arguments_and_evaluation_order() {
        let details = calculation_details("sqrt(9 + 7) + abs(-2)").unwrap();
        assert_eq!(
            details.lines,
            ["9 + 7 = 16", "sqrt(16) = 4", "abs(-2) = 2", "4 + 2 = 6"]
        );
        assert_eq!(
            calculation_details("sqrt(2)").unwrap().lines,
            ["sqrt(2) ≈ 1.4142135624"]
        );
        assert!(calculation_details("=sqrt(-1)^0").is_none());
        let converted = calculation_details("sqrt(81) m to cm").unwrap();
        assert_eq!(converted.heading, "Length");
        assert_eq!(converted.lines[0], "9 m");
    }

    #[test]
    fn aggregate_steps_use_computed_arguments_and_bound_long_lists() {
        let details = calculation_details("avg(min(5,2+1),-3,12)").unwrap();
        assert_eq!(
            details.lines,
            ["2 + 1 = 3", "min(5, 3) = 3", "avg(3, -3, 12) = 4"]
        );
        assert_eq!(
            calculation_details("平均(1,2,2)").unwrap().lines,
            ["avg(1, 2, 2) ≈ 1.6666666667"]
        );
        assert_eq!(
            calculation_details("sum(1,2,3,4,5,6)").unwrap().lines,
            ["sum(1, 2, …, 6) = 21"]
        );
        let converted = calculation_details("平均（10，20，30）分钟转秒").unwrap();
        assert_eq!(converted.heading, "Time");
        assert_eq!(converted.lines[0], "20 min");
    }

    #[test]
    fn rounding_steps_never_display_an_argument_on_the_wrong_side_of_a_boundary() {
        for (query, step) in [
            ("floor(0.29*100)", "floor(28.999999999999996) = 28"),
            ("ceil((0.1+0.2)*10)", "ceil(3.0000000000000004) = 4"),
            ("round(-0.49999999999)", "round(-0.49999999999) = 0"),
            ("round(1/3)", "round(0.3333333333) ≈ 0"),
        ] {
            let details = calculation_details(query).unwrap();
            assert_eq!(details.lines.last().unwrap(), step, "{query}");
        }
    }

    #[test]
    fn explanations_preserve_invalid_and_search_modes() {
        for query in ["42", "apps:2+3", "=1/0", "=-1K to C", "Editor"] {
            assert!(calculation_details(query).is_none(), "{query}");
        }
        assert!(calculation_details("1+2+3+4+5+6").unwrap().lines.len() <= 4);
    }

    #[test]
    fn conversion_explanations_show_temperature_offsets_and_storage_units() {
        let temperature = calculation_details("0 C to F").unwrap();
        assert_eq!(temperature.heading, "Temperature");
        assert!(temperature.lines.contains(&"0 °C".into()));
        assert!(temperature.lines.contains(&"= 273.15 K".into()));
        assert!(!temperature.lines.iter().any(|line| line.ends_with("°F")));
        let duration = calculation_details("1h30min to s").unwrap();
        assert_eq!(duration.heading, "Time");
        assert_eq!(duration.lines[0], "1.5 h");
        let storage = calculation_details("1 MiB to B").unwrap();
        assert_eq!(storage.heading, "Storage");
        assert!(storage.lines.contains(&"1 MiB".into()));
    }

    #[test]
    fn negative_operands_and_truncated_steps_are_clear() {
        let details = calculation_details("(-2)^2").unwrap();
        assert_eq!(details.lines.last().unwrap(), "(-2) ^ 2 = 4");
        assert_eq!(details.lines.len(), 1);
        assert_eq!(
            calculation_details("-2^2").unwrap().lines.last().unwrap(),
            "−4 = -4"
        );
        let long = calculation_details("1+2+3+4+5+6").unwrap();
        assert_eq!(long.caption, "5 steps");
        assert_eq!(long.lines[2], "…  2 intermediate steps");
        assert_eq!(long.lines[3], "15 + 6 = 21");
        assert_eq!(calculation_details("1+2").unwrap().caption, "1 step");
        assert!(calculation_details("0.3333333333333333*3").unwrap().lines[0].contains('≈'));
    }

    #[test]
    fn normalized_input_is_not_repeated_in_equivalents() {
        let details = calculation_details("5 公里 to mi").unwrap();
        assert_eq!(details.caption, "Equivalent values");
        assert_eq!(details.lines.first().unwrap(), "5 km");
        assert!(details.lines.contains(&"= 5000 m".into()));
        assert_eq!(
            details
                .lines
                .iter()
                .filter(|line| line.ends_with("km"))
                .count(),
            1
        );
        assert!(!details.lines.iter().any(|line| line.ends_with("mi")));
        assert!(calculation_details("=-1 K to C").is_none());
    }
}

#[cfg(test)]
mod split_layout_tests {
    use super::*;

    #[test]
    fn split_memory_requires_explicit_general_search_phrases() {
        assert_eq!(
            split_layout_rows(&parse_query(" SPLIT ")),
            [
                LauncherRow::SplitLayout(SplitLayoutAction::Restore),
                LauncherRow::SplitLayout(SplitLayoutAction::Save),
            ]
        );
        assert_eq!(
            split_layout_rows(&parse_query("forget   split")),
            [LauncherRow::SplitLayout(SplitLayoutAction::Forget),]
        );
        for query in [
            "spl",
            "split editor",
            "editor split",
            "apps: split",
            "windows: split",
            "settings: split",
            "scenes: split",
            "sessions: split",
            "> restore split",
        ] {
            assert!(split_layout_rows(&parse_query(query)).is_empty(), "{query}");
        }
        assert!(split_layout_rows(&QueryMode::Restore("split".into())).is_empty());
    }
}
