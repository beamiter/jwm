//! Backend-independent modal system UI state.

mod activities;
mod query;
pub use query::QueryHistory;
pub(crate) use query::{QueryMove, QueryRevision};
mod shortcuts;
mod wallpapers;
pub use activities::ActivityAction;
mod appearance;
mod hub;
pub use hub::{HubSearch, LauncherControl};
mod notices;
pub use notices::{NoticeScope, NoticeView};
mod launcher_results;
pub use launcher_results::LauncherInline;
use launcher_results::RefreshSource;
pub(crate) use launcher_results::detail_line;

use super::search_terms::{compose_key, lowercase_key};
use crate::backend::api::{AppearanceScope, ClipboardScope};
use crate::backend::compositor_common::switcher_cards::MAX_CARDS;
use crate::core::models::ClientKey;
use crate::jwm::features::clipboard::{ClipboardClearScope, ClipboardQuery};
use crate::jwm::features::connectivity::BackgroundJob;
use crate::jwm::features::launcher::{LauncherRow, QueryMode, WindowEntry};
use crate::jwm::features::shell_hub::ShellHubRoute;
use unicode_segmentation::UnicodeSegmentation;

/// Longest interactive filter accepted by shell panels.
///
/// Every typed character can trigger a complete row filter (and, for the
/// launcher, ranking plus calculator parsing). Bounding the query keeps a
/// held key or an input-method burst from growing the compositor's heap and
/// per-keystroke work without limit. 256 characters is already wider than
/// any query the single-line panels can display usefully.
const MAX_SHELL_QUERY_CHARS: usize = 256;

pub(super) use super::search_terms::pop_grapheme as pop_shell_query;

pub(super) fn delete_last_query_word(query: &mut String) {
    query.truncate(previous_word(query));
}

fn previous_word(query: &str) -> usize {
    // Keep the shell's whitespace rule even for paths and CJK phrases.
    // A space with a combining mark is one separator, never two edits.
    let mut start = 0;
    let mut after_space = true;
    for (index, grapheme) in query.grapheme_indices(true) {
        let space = grapheme.starts_with(char::is_whitespace);
        if after_space && !space {
            start = index;
        }
        after_space = space;
    }
    start
}

pub(super) fn push_shell_query(query: &mut String, ch: char) -> bool {
    if query.chars().count() >= MAX_SHELL_QUERY_CHARS {
        return false;
    }
    query.push(ch);
    true
}
use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Application menus change infrequently, but the directories behind them can
/// be large (and PATH can contain slow mounts). Re-openings inside this window
/// reuse the last complete catalog; once it expires, the old catalog remains
/// visible while a worker builds its replacement.
pub(crate) const APPLICATION_CATALOG_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_APPLICATION_ROOTS: usize = 64;
const MAX_APPLICATION_DIRECTORIES: usize = 512;
const MAX_APPLICATION_DIRECTORY_ENTRIES: usize = 8192;
const MAX_DESKTOP_FILES: usize = 4096;
const MAX_DESKTOP_FILE_BYTES: u64 = 256 * 1024;
const MAX_DESKTOP_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DISCOVERED_APPLICATIONS: usize = 4096;
const MAX_PATH_DIRECTORIES: usize = 256;
const MAX_PATH_ENTRIES: usize = 8192;

#[derive(Default)]
struct ApplicationScanBudget {
    directories: usize,
    directory_entries: usize,
    desktop_files: usize,
    desktop_bytes: u64,
    /// Higher-priority roots claim IDs even for hidden entries. Byte IDs
    /// avoid aliasing distinct non-UTF-8 filenames through lossy conversion.
    desktop_ids: HashSet<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchEntry {
    /// Stable, untranslated name for deduplication and launch history.
    pub name: String,
    display_name: Option<String>,
    /// Localized desktop-entry Comment, kept out of command matching.
    description: Option<String>,
    pub command: Vec<String>,
    /// `Terminal=true` in the desktop entry: the program draws no window of
    /// its own and has to be given one.
    pub terminal: bool,
    /// The desktop entry's `Icon=` value: an icon-theme name or an absolute
    /// raster path. Resolved to a file lazily, one visible row at a time —
    /// never during the scan, so a theme walk cannot slow the catalog worker
    /// down by a directory read per entry.
    pub icon: Option<String>,
    /// A desktop file may have a non-UTF-8 or oversized ID. Its applications
    /// still belong to the desktop catalog, even without a usable ID.
    from_desktop_file: bool,
    /// Exact desktop app ID (without .desktop) and optional explicit X11 class.
    pub(crate) desktop_id: Option<String>,
    pub(crate) startup_wm_class: Option<String>,
    search: String,
    /// Alternate names and desktop keywords are never persisted as IDs.
    aliases: Vec<String>,
    /// Lowercased display name retained beside the catalog entry so every
    /// query can use it as a sort tie-breaker without allocating in the
    /// comparator.
    sort_key: String,
}

impl LaunchEntry {
    pub(super) fn new(
        name: String,
        command: Vec<String>,
        terminal: bool,
        icon: Option<String>,
        search: String,
    ) -> Self {
        let sort_key = lowercase_key(&name);
        Self {
            name,
            display_name: None,
            description: None,
            command,
            terminal,
            icon,
            from_desktop_file: false,
            desktop_id: None,
            startup_wm_class: None,
            search: compose_key(search),
            aliases: Vec::new(),
            sort_key,
        }
    }

    fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }
}

/// What activating a launcher row asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchChoice {
    /// The name the usage ranking is kept under.
    pub id: String,
    pub command: Vec<String>,
    pub terminal: bool,
}

/// Structured content of the modal system UI panel, consumed by the
/// compositor's styled-card renderer (rounded panel, search bar, highlighted
/// selection row) and by [`SystemUiState::overlay_text`] for flat text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayParts {
    pub title: String,
    /// Display text for the field. A password contributes only its mask.
    pub query: Option<String>,
    pub items: Vec<String>,
    /// Raster icon paths resolved for `items`, one slot per row. `Some` only
    /// for the panels that carry row icons (the launcher and the window
    /// switcher) when at least one row resolved one — and then always exactly
    /// as long as `items`. Every other panel leaves this `None` and lays out
    /// byte-identically to before.
    pub icons: Option<Vec<Option<String>>>,
    /// Row in `items` to highlight.
    pub selected: Option<usize>,
    pub hint: String,
    /// Where `items` sits in a longer list, for panels that only send a slice
    /// of one. The renderer draws a scroll indicator from it; without it a
    /// windowed list looks exactly like a complete one.
    pub scroll: Option<crate::backend::api::ScrollWindow>,
}

/// The payload's icon contract: a panel carries row icons only when the vec
/// covers every row and at least one of them resolved. Otherwise `None` — the
/// panel keeps the text-only layout it has always had, pixel for pixel.
fn row_icon_payload(icons: Vec<Option<String>>, items_len: usize) -> Option<Vec<Option<String>>> {
    (icons.len() == items_len && icons.iter().any(Option::is_some)).then_some(icons)
}

/// A notification-center row's icon: the record's app name as the resolution
/// key, as-is, through the same cached resolver the switcher's window rows
/// use (an empty instance leg simply adds nothing). App names are free-form
/// sender strings rather than desktop ids — anything with whitespace or a
/// separator is not even a lookup key — so a miss is the common case, and a
/// cheap one: the resolver caches misses as eagerly as hits. `None` leaves
/// the row text-only, exactly as it was.
fn notification_row_icon(app: &str) -> Option<String> {
    crate::jwm::features::launcher::resolve_window_icon(app, "")
}

pub use crate::backend::api::OutputPlacement as MonitorLayoutEntry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorDirection {
    Left,
    Right,
    Above,
    Below,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MonitorAlignment {
    Start,
    Center,
    End,
}

/// What a lock card is locking.
///
/// Both scopes draw the same opaque card and both want the password; what
/// differs is the boundary. A session lock owns every output and the only
/// way past it is the password. A monitor lock owns one output's shade —
/// the rest of the desktop is live behind the card — so Escape may back out
/// of the prompt and leave the shade where it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockScope {
    #[default]
    Session,
    /// The lock shade on this monitor number; see
    /// [`crate::jwm::features::monitor_lock`].
    Monitor(i32),
}

impl LockScope {
    /// The monitor whose shade this card would lift, if it is not the
    /// session lock.
    #[must_use]
    pub fn monitor(self) -> Option<i32> {
        match self {
            Self::Session => None,
            Self::Monitor(num) => Some(num),
        }
    }
}

const LAUNCHER_ROWS: usize = 12;

#[derive(Clone, Copy, Debug)]
struct ListSlice {
    first: usize,
    visible: usize,
    rendered: usize,
    total: usize,
    fraction: f32,
    position: f64,
}

/// A pointer viewport follows its first displayed item across asynchronous
/// refreshes, including the selected notification's inserted action strip.
struct ListViewportAnchor {
    key: Option<String>,
    strip: bool,
    position: f64,
}

impl ListSlice {
    fn new(position: Option<f64>, fallback: usize, total: usize, window: usize) -> Self {
        let visible = total.min(window);
        let last = total.saturating_sub(visible) as f64;
        let position = position
            .filter(|value| value.is_finite())
            .unwrap_or(fallback as f64)
            .clamp(0.0, last);
        let first = position.floor() as usize;
        let fraction = (position - first as f64) as f32;
        let rendered = (visible + usize::from(fraction > 0.0)).min(total.saturating_sub(first));
        Self {
            first,
            visible,
            rendered,
            total,
            fraction,
            position,
        }
    }

    fn selected(self, selected: usize) -> Option<usize> {
        selected
            .checked_sub(self.first)
            .filter(|row| *row < self.rendered)
    }
}

/// Keep just the original settings query and selection when opening a
/// control. The launcher reuses its history and rebuilds live rows on return.
#[derive(Debug, Clone)]
pub struct LauncherReturn {
    query: String,
    control: ControlKind,
    usage: super::launcher::UsageStore,
}

#[derive(Debug, Default)]
pub enum SystemUiState {
    #[default]
    Inactive,
    Launcher {
        /// Independent pointer viewport; keyboard navigation restores follow-selection.
        list_scroll: Option<f64>,
        /// The number of fully visible results on the current output.
        row_limit: Option<usize>,
        query: String,
        query_history: QueryHistory,
        entries: Arc<[LaunchEntry]>,
        /// Windows present on open. Property and location updates retain
        /// the snapshot's order and the association with each ClientKey.
        windows: Vec<crate::jwm::features::launcher::WindowEntry>,
        sessions: Vec<crate::jwm::features::launcher::AgentEntry>,
        scenes: Vec<super::workscenes::Workscene>,
        controls: Vec<LauncherControl>,
        matches: Vec<crate::jwm::features::launcher::LauncherRow>,
        selected: usize,
        /// Launch history, so what the user actually runs is at the top.
        usage: crate::jwm::features::launcher::UsageStore,
        /// A calculator answer or command replaces the entire result list.
        inline: Option<LauncherInline>,
        /// No complete catalog exists yet and the first background scan is in
        /// flight. A stale refresh never sets this: its old rows stay usable.
        indexing: bool,
        /// Generational identities for the minimized-only recovery picker.
        restore_targets: Option<Vec<(u64, crate::core::models::ClientKey)>>,
    },
    Info {
        list_scroll: Option<f64>,
        title: String,
        lines: Vec<crate::backend::api::ShortcutRow>,
        scope: Option<crate::backend::api::ShortcutScope>,
        query: String,
        query_history: QueryHistory,
        matches: Vec<usize>,
        offset: usize,
        visible_rows: usize,
    },
    /// The film strip of layout thumbnails. Its own panel rather than a list,
    /// so it carries only the picker state; see
    /// [`crate::jwm::features::layout_picker`].
    LayoutPicker(crate::jwm::features::LayoutPickerState),
    /// The grid of per-tag wireframe cells. Its own panel rather than a list,
    /// so it carries only the overview state; see
    /// [`crate::jwm::features::tags_overview`].
    TagsOverview(crate::jwm::features::TagsOverviewState),
    MonitorLayout {
        entries: Vec<MonitorLayoutEntry>,
        selected: usize,
        reference: usize,
        message: String,
    },
    Locked {
        /// Whether this card locks the session or one monitor's shade. It
        /// rides inside the lock state so that dropping the card drops the
        /// scope with it, the way the auth slot does.
        scope: LockScope,
        password: String,
        message: String,
        /// The "HH:MM" row, refreshed on the wall-clock minute by the event
        /// loop's lock-clock tick. Formatted 24-hour, matching the calendar
        /// card's clock line.
        clock: String,
        /// The spelled-out date row under the clock, refreshed with it.
        date: String,
        /// Whether the "Caps Lock is on" row is showing. Read back from the
        /// live modifier mask on every key event the lock receives.
        caps_lock: bool,
        /// The now-playing row, formatted by the media feature exactly as
        /// the control center renders it minus the transport cluster. `None`
        /// when no player is active — the row is absent then, not blank, so
        /// a player-less lock screen is byte-identical to one built before
        /// the row existed. Every bridge push re-feeds it through
        /// [`Self::set_lock_now_playing`]; like the clock it is display text
        /// only, and like the auth slot it lives inside the lock state, so
        /// unlocking clears nothing extra.
        now_playing: Option<String>,
        /// The one-shot PAM authentication behind Enter. It lives in the
        /// lock state itself — not beside it on the WM — so a lock that
        /// goes away takes its worker handle with it (the worker still
        /// wipes the password; only the answer is discarded). PAM blocks
        /// for seconds on a wrong password, and arbitrarily long on
        /// pam_sss/fingerprint/faillock, which is why it runs on a worker
        /// thread at all; see [`AuthAttempt`].
        auth: AuthAttempt,
    },
    ControlCenter {
        entries: Vec<ControlEntry>,
        selected: usize,
        /// Whether the selected row has been armed by a first Enter, for the
        /// rows whose "off" state the user cannot recover from. Moving the
        /// selection disarms it.
        armed: bool,
        /// The full Shell Hub adds navigation routes, grouped sections and a
        /// scrolling viewport. Tests and compact callers can retain the legacy
        /// flat control list by leaving this false.
        shell_hub: bool,
        visible_lines: usize,
        grid: Option<Arc<crate::backend::compositor_common::system_ui_panel::hub::HubGrid>>,
        search: Option<Box<HubSearch>>,
        launcher_return: Option<Box<LauncherReturn>>,
    },
    /// Notifications, Wi-Fi networks, Bluetooth devices, and wallpapers are
    /// all the same panel: a scrolling list with a status line and an
    /// optional prompt. Only what a row *means* differs, which is
    /// what [`ListKind`] and [`RowData`] carry.
    ListPanel {
        list_scroll: Option<f64>,
        /// Search pickers share a height budget. Specialized layouts set
        /// their own capacity on `kind`.
        row_limit: Option<usize>,
        kind: ListKind,
        rows: Vec<ListRow>,
        /// Wallpaper, appearance or media catalog, or the switcher’s frozen identities.
        /// `rows` is the current filtered view.
        /// Other lists source their rows from live feature state and leave it
        /// empty. Sharing the catalog keeps render snapshots inexpensive.
        source_rows: Option<Arc<[ListRow]>>,
        /// Exact sender and return context during a notification drill-down.
        notice_scope: Option<Arc<NoticeScope>>,
        /// Clipboard selection belongs to this picker instance, never to the
        /// shared history, IPC snapshot or a future visit to the picker.
        clipboard_selection: Option<Box<super::clipboard::ClipboardSelection>>,
        /// Raster icon paths aligned with `rows`, resolved when the list was
        /// built; empty for every kind but the window switcher and the
        /// notification center, the two lists whose rows stand for
        /// applications. Kept beside the rows rather than inside them:
        /// `ListRow` literals exist in code this crate does not own, so the
        /// row type cannot grow a field.
        row_icons: Vec<Option<String>>,
        selected: usize,
        /// Status line: scanning, connecting, or why something failed.
        message: String,
        /// What the panel is currently asking for, if anything.
        prompt: Option<PromptKind>,
        /// Clipboard, appearance, wallpaper, switcher and media query. Their rows are the
        /// filtered view, so refreshes reapply it. Other list kinds leave this
        /// empty and render no query bar.
        query: String,
        query_history: QueryHistory,
        /// Shown when the list is empty and there is no message.
        empty: String,
    },
    Calendar {
        view: crate::jwm::features::CalendarView,
        /// Independent draft and fitted row stride for the year chooser.
        overview: Option<super::calendar::YearOverview>,
        /// Retain 31 when browsing through a shorter month.
        preferred_day: u32,
        /// Fixed endpoint until Space or the range button releases it.
        anchor: Option<chrono::NaiveDate>,
        copied: Option<bool>,
        /// The clock line above the grid, captured when the card opened.
        clock: String,
    },
    SessionMenu {
        entries: Vec<crate::jwm::features::SessionAction>,
        selected: usize,
        /// Whether the selected row has been armed by a first Enter. Moving
        /// the selection disarms it.
        armed: bool,
    },
}

/// What a [`SystemUiState::ListPanel`] prompt is asking for. Wi-Fi asks for a
/// passphrase; Bluetooth pairing adds agent-driven shapes, and the clipboard
/// asks before clearing its history. The
/// secret-carrying variants are wiped before their buffers are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// Wi-Fi passphrase; masked while typing.
    Passphrase(ZeroizingPassword),
    /// Pairing PIN (or numeric passkey); masked while typing. `device` names
    /// the target so the line still says what is being paired.
    Pin { typed: String, device: String },
    /// Numeric comparison: the user confirms both sides show this passkey.
    Confirm { passkey: u32, device: String },
    /// Code the user types on the device itself; no input on this panel.
    Display { code: String, device: String },
    /// Something out there asked for something. `service` is `None` for a
    /// device wanting to bond and `Some(name)` for a bonded device wanting a
    /// profile. Only reachable while an inbound window is armed.
    Authorize {
        device: String,
        service: Option<String>,
    },
    /// Counts include entries outside the filter. A history refresh
    /// cancels the question, even if the counts did not change.
    ClearClipboard {
        scope: ClipboardClearScope,
        count: usize,
        pinned: usize,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipboardRefresh {
    Edit,
    History,
    Marks,
}

fn clipboard_clear_question(scope: ClipboardClearScope, count: usize, pinned: usize) -> String {
    match scope {
        ClipboardClearScope::Unpinned => format!(
            "\u{f071}  Clear all {} unpinned across history? Keep {pinned} pinned.",
            count - pinned
        ),
        ClipboardClearScope::All if pinned > 0 => {
            format!("\u{f071}  Clear all {count} history entries, including {pinned} pinned?")
        }
        ClipboardClearScope::All => format!("\u{f071}  Clear all {count} history entries?"),
    }
}

impl PromptKind {
    /// Whether this prompt is part of a Bluetooth pairing session (as opposed
    /// to a Wi-Fi passphrase or a clipboard confirmation).
    #[must_use]
    pub fn is_pairing(&self) -> bool {
        matches!(
            self,
            Self::Pin { .. } | Self::Confirm { .. } | Self::Display { .. } | Self::Authorize { .. }
        )
    }

    /// The editable secret buffer, for the prompts that have one.
    fn secret(&mut self) -> Option<&mut String> {
        match self {
            Self::Passphrase(typed) => Some(&mut typed.0),
            Self::Pin { typed, .. } => Some(typed),
            Self::Confirm { .. }
            | Self::Display { .. }
            | Self::Authorize { .. }
            | Self::ClearClipboard { .. } => None,
        }
    }

    /// Overwrite any secret buffer before it is dropped, so a cancelled
    /// prompt does not leave the secret sitting in a freed allocation.
    fn wipe(&mut self) {
        if let Some(typed) = self.secret() {
            wipe_secret(typed);
        }
    }

    /// A copy safe to keep in a second allocation: secrets are blanked, the
    /// passkey/code a prompt *displays* are not secret and stay.
    fn redacted_clone(&self) -> Self {
        match self {
            Self::Passphrase(_) => Self::Passphrase(Default::default()),
            Self::Pin { device, .. } => Self::Pin {
                typed: String::new(),
                device: device.clone(),
            },
            Self::Confirm { passkey, device } => Self::Confirm {
                passkey: *passkey,
                device: device.clone(),
            },
            Self::Display { code, device } => Self::Display {
                code: code.clone(),
                device: device.clone(),
            },
            Self::Authorize { device, service } => Self::Authorize {
                device: device.clone(),
                service: service.clone(),
            },
            Self::ClearClipboard { .. } => self.clone(),
        }
    }

    /// Whether this prompt is a plain yes/no. Both the numeric comparison and
    /// an inbound authorization are answered by the same keys, so the input
    /// layer asks this rather than matching two variants.
    #[must_use]
    pub fn is_yes_no(&self) -> bool {
        matches!(self, Self::Confirm { .. } | Self::Authorize { .. })
    }
}

/// What a [`SystemUiState::ListPanel`] is listing. Decides the title, the
/// hint, and how many rows fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    LiveActivities {
        refresh: std::time::Instant,
    },
    Notifications(NoticeView),
    NotificationSearch(NoticeView),
    Clipboard,
    Wifi,
    Bluetooth,
    Wallpaper {
        live_available: bool,
        scope: crate::backend::api::WallpaperScope,
        visible_rows: usize,
    },
    Theme,
    /// Full settings page. Its page size is also used for scrolling and hit tests.
    Appearance {
        scope: AppearanceScope,
        /// Last preset in each category, indexed in the fixed, unfiltered catalog.
        remembered: [Option<u8>; AppearanceScope::ORDER.len()],
        visible_rows: usize,
        focus: Option<crate::backend::api::PreviewAction>,
    },
    Workscene,
    AudioOutput,
    AudioInput,
    /// MPRIS bus suffixes the control-center media row can pin — the `o`
    /// picker counterpart of the `p` cycle key.
    MediaPlayers,
    Music,
    Video,
    /// The Alt+Tab MRU switcher. Unlike the other lists it is not opened to
    /// be browsed: it exists for one held-modifier gesture and closes the
    /// moment the modifier comes up.
    WindowSwitcher,
    /// Same gesture, restricted to peers of the focused application.
    ApplicationSwitcher,
    /// Keyboard switchers retain their scope and the current output's card
    /// capacity. Legacy list switchers remain available to touchpad gestures.
    SwitcherCards {
        application_only: bool,
        /// Filtering by app alone keeps digits and window-close shortcuts.
        editing: bool,
        capacity: usize,
        decision: Option<crate::jwm::features::switcher::SwitcherDecision>,
    },
}

pub(crate) enum NotificationEdit {
    Search(&'static str),
    Cancel,
    Type(char),
    Backspace,
    DeleteWord,
    Clear,
}

impl ListKind {
    pub(crate) fn is_switcher(self) -> bool {
        matches!(
            self,
            Self::WindowSwitcher | Self::ApplicationSwitcher | Self::SwitcherCards { .. }
        )
    }

    fn notifications(self) -> bool {
        matches!(self, Self::Notifications(_) | Self::NotificationSearch(_))
    }

    fn title(self) -> &'static str {
        match self {
            Self::LiveActivities { .. } => "Live activities",
            Self::Notifications(_) | Self::NotificationSearch(_) => "!  NOTIFICATIONS",
            Self::Clipboard => "\u{f0ea}  Clipboard",
            Self::Wifi if wifi_icons_available() => "\u{f1eb}  WI-FI",
            Self::Wifi => "WI-FI",
            Self::Bluetooth => "\u{f293}  BLUETOOTH",
            Self::Wallpaper { .. } => "\u{f03e}  WALLPAPER",
            Self::Theme => "THEME",
            Self::Appearance { .. } => "APPEARANCE",
            Self::Workscene => "WORK SCENE · PREVIEW",
            Self::AudioOutput => "\u{f028}  AUDIO OUTPUT",
            Self::AudioInput => "\u{f130}  AUDIO INPUT",
            Self::MediaPlayers => "\u{f001}  PLAYERS",
            Self::Music => "\u{f001}  MUSIC",
            Self::Video => "\u{f008}  VIDEO",
            Self::WindowSwitcher => "\u{f0ec}  Switch windows",
            Self::ApplicationSwitcher => "\u{f0ec}  Switch app windows",
            Self::SwitcherCards {
                application_only: true,
                ..
            } => "App Windows",
            Self::SwitcherCards {
                application_only: false,
                ..
            } => "Windows",
        }
    }

    fn hint(self, prompt: Option<&PromptKind>) -> &'static str {
        if let Some(prompt) = prompt {
            return match prompt {
                PromptKind::Passphrase(_) => "Enter  connect    Esc  cancel",
                PromptKind::Pin { .. } => "Enter  submit    Esc  cancel pairing",
                // `n` and `Esc` are not the same key: `n` answers this one
                // request, `Esc` ends the session. For an inbound window that
                // is the difference between refusing one device and closing
                // the whole armed window, so the hints name them apart.
                PromptKind::Confirm { .. } => {
                    "y/Enter  confirm    n  reject    Esc  cancel pairing"
                }
                PromptKind::Display { .. } => "Esc  cancel pairing",
                PromptKind::Authorize { .. } => "y/Enter  allow    n  refuse    Esc  close window",
                PromptKind::ClearClipboard {
                    scope: ClipboardClearScope::Unpinned,
                    ..
                } => "Enter  clear unpinned only    Esc / click outside  cancel",
                PromptKind::ClearClipboard { .. } => {
                    "Enter  clear all history    Esc / click outside  cancel"
                }
            };
        }
        match self {
            Self::LiveActivities { .. } => "↑/↓  select    Enter  activate    Esc  close",
            Self::Notifications(_) => {
                "Esc close  / search  d dismiss  c clear  Click/Enter  Left/Right  1-6"
            }
            Self::NotificationSearch(_) => {
                "Esc end search   ←/→ action   Enter activate   Del dismiss   Ctrl+U clear filter"
            }
            Self::Clipboard => {
                "Ctrl+Tab filter   Ctrl+P pin   Enter copy   Ctrl+Shift+Del keep pins   Del forget   Ctrl+Del clear all"
            }
            Self::Wifi => {
                "Click/Enter  join    ↑/↓  select    r  rescan    d / middle-click  forget    Esc  close"
            }
            Self::Bluetooth => {
                "Enter  connect/pair    s  scan    a  accept incoming    r  refresh    d / middle-click  forget    Esc"
            }
            Self::Wallpaper { .. } => "Enter apply   Ctrl+Tab category   F5 refresh   Esc close",
            Self::Appearance { .. } => {
                "Space preview   Enter choose   Ctrl+Tab category   Ctrl+Enter session   Esc back"
            }
            Self::Theme => {
                "Space preview · Enter choose · Home/End/Pg jump · Ctrl+Enter  session only · Esc"
            }
            Self::Music | Self::Video => {
                "type  filter    Enter  play    Shift+Enter  enqueue    Ctrl+Enter  play list    F5  refresh    Esc"
            }
            Self::AudioOutput | Self::AudioInput | Self::MediaPlayers => {
                "Click/Enter  use    \u{f062}/\u{f063}  select    Esc  close"
            }
            Self::Workscene => "Enter/click  perform selected action    ↑/↓  choose    Esc  cancel",
            // The live overlay substitutes the gesture's actual modifier.
            Self::WindowSwitcher | Self::ApplicationSwitcher | Self::SwitcherCards { .. } => {
                "1–9  select   Enter  switch    Del  close    Esc  cancel"
            }
        }
    }

    /// Rows drawn at once. Notifications get more because their history is
    /// the one list users scroll rather than pick from.
    fn window(self) -> usize {
        match self {
            Self::SwitcherCards { capacity, .. } => capacity.clamp(1, MAX_CARDS),
            Self::Notifications(view) | Self::NotificationSearch(view) => {
                view.capacity.unwrap_or(14)
            }
            Self::Clipboard => 14,
            Self::Appearance { visible_rows, .. } | Self::Wallpaper { visible_rows, .. } => {
                visible_rows.max(1)
            }
            Self::Theme => {
                let cfg = crate::config::CONFIG.load();
                let pixels =
                    crate::backend::compositor_font::ui_font_pixel_size(cfg.system_ui_font());
                ((12.0 * 18.0 / pixels).floor() as usize).clamp(6, 12)
            }
            _ => 12,
        }
    }
}

/// What activating a row does, per kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowData {
    Activity {
        display: Box<crate::backend::api::ActivityRow>,
        action: ActivityAction,
    },
    Notification {
        id: u32,
        /// Exact sender and current action shown when the row was built.
        sender: Option<super::notifications::SenderMute>,
        /// The buttons the sender offered, in its order.
        actions: Vec<crate::jwm::features::notifications::NotificationAction>,
        /// Which of them Return would invoke. Per row rather than per panel,
        /// so moving between rows does not lose where the user was.
        cursor: usize,
    },
    /// Position in the history, which is what the caller acts on.
    Clipboard {
        index: usize,
        detail_start: usize,
        /// Right-aligned pin, history position and size for this copy.
        details: String,
    },
    /// Whether the network is secured, i.e. may need a passphrase. `armed`
    /// is the two-press forget confirm (`d` / middle-click arms, same again
    /// deletes the saved profile); it lives on the row so a refresh — which
    /// rebuilds the rows — disarms it, the way moving the selection does.
    Wifi {
        secured: bool,
        armed: bool,
    },
    /// `connect`, `disconnect`, or `pair`, decided when the list was built.
    /// `name` is the display name, which pairing prompts use to name the
    /// device even after a refresh shuffled the rows. `armed` is the same
    /// two-press forget confirm the Wi-Fi row carries.
    Bluetooth {
        action: &'static str,
        name: String,
        armed: bool,
    },
    Wallpaper,
    Theme,
    Workscene,
    /// The device id lives in the row's key, the way the wallpaper path does.
    AudioDevice,
    /// The MPRIS bus suffix lives in the row's key.
    MediaPlayer,
    /// Absolute local media path in the row's key.
    MediaFile,
    /// The frozen native ID and managed instance of a switcher row.
    WindowSwitcher {
        window: u64,
        client_key: ClientKey,
    },
}

/// One row of a list panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRow {
    /// Stable identity: the SSID, the device address, the wallpaper path.
    /// Used to hold the selection steady across a refresh.
    pub key: String,
    pub text: String,
    pub data: RowData,
}

/// Rebuild from an immutable catalog after a wider query or a scan. When
/// typing only narrows the view, keep the matching rows and their strings.
fn filter_library_rows<'a>(
    rows: &mut Vec<ListRow>,
    selected: &mut usize,
    catalog: Option<&[ListRow]>,
    words: impl IntoIterator<Item = &'a str>,
    kind: ListKind,
) {
    let query = super::wallpaper::LibraryQuery::new(words);
    let previous = rows.get(*selected).map(|row| row.key.clone());
    let matches = |row: &ListRow| {
        if let ListKind::Wallpaper { scope, .. } = kind
            && !scope.includes(&row.key)
        {
            return false;
        }
        query.matches(&row.key, &row.text)
    };
    if let Some(source) = catalog {
        rows.clear();
        rows.extend(source.iter().filter(|row| matches(row)).cloned());
    } else {
        rows.retain(matches);
    }
    *selected = previous
        .and_then(|key| rows.iter().position(|row| row.key == key))
        .unwrap_or(0);
}

impl RowData {
    /// Whether this row is armed for the two-press forget confirm.
    fn forget_armed(&self) -> bool {
        matches!(
            self,
            Self::Wifi { armed: true, .. } | Self::Bluetooth { armed: true, .. }
        )
    }

    /// Arm or disarm the row's forget confirm. Kinds with nothing to forget
    /// carry no flag and ignore this.
    fn set_forget_armed(&mut self, value: bool) {
        match self {
            Self::Wifi { armed, .. } | Self::Bluetooth { armed, .. } => *armed = value,
            _ => {}
        }
    }
}

/// Moving the selection cancels an armed decision, the way the control
/// center's armed rows disarm: the confirmation belongs to the row the user
/// was looking at.
fn disarm_list_rows(rows: &mut [ListRow]) {
    for row in rows {
        row.data.set_forget_armed(false);
        row.cancel_recording_stop();
    }
}

/// What a `d` press in a picker decided: the two-press confirm for a
/// destructive row, mirroring the control center's armed Enter — the first
/// press arms, moving the selection disarms, the second press on the same
/// row executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgetPlan {
    /// First press on a forgettable row: it is armed now; nothing was
    /// removed.
    Armed,
    /// Second press on the armed row: remove it. The payload is the row's
    /// stable key — the byte-exact SSID, the device address.
    Execute(String),
    /// The row names nothing that can be forgotten: a Bluetooth device the
    /// controller never bonded has no bond to remove.
    Unavailable,
}

/// Step (in percent) that Left/Right and scroll-on-slider apply to a
/// slider row.
pub const SLIDER_STEP: i32 = 5;

/// One row of the control center: sliders react to Left/Right, toggles and
/// actions to Return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    /// A route from the shell's home surface to another native panel.
    Shell(ShellHubRoute),
    /// Transport row for the active MPRIS player: Left/Right skip, Return
    /// toggles playback.
    Media,
    /// Wi-Fi radio toggle; the label carries the connection and signal.
    Network,
    /// Bluetooth controller toggle.
    Bluetooth,
    Volume,
    Brightness,
    /// Saved placement for the monitor that opened the shell.
    BarPosition,
    /// Global physical bar dimensions. Keyboard/Enter adjust bounded values.
    BarThickness,
    BarPadding,
    /// Opens the output-device picker; the label carries the device in use.
    AudioOutput,
    /// Opens the input-device picker.
    AudioInput,
    /// Read-only battery readout; no interaction.
    Battery,
    /// Read-only machine CPU load.
    Cpu,
    /// Read-only memory in use.
    Memory,
    /// Read-only network throughput.
    NetworkThroughput,
    /// Power profile selector: Left/Right / Enter / wheel cycle the driver's
    /// profiles.
    PowerProfile,
    NightLight,
    DoNotDisturb,
    /// Caffeine: hold the session awake, overriding the idle policy.
    Caffeine,
    LockScreen,
    /// Puts the monitor in use behind a lock shade. Present only while that
    /// is actually possible — see [`crate::jwm::features::monitor_lock`] for
    /// what "possible" means (two outputs, one of them staying unlocked, a
    /// compositor to draw the shade with).
    LockMonitor,
    /// Asks for the password that lifts the most recently locked monitor's
    /// shade. Present only while a monitor is locked. The lock key asks too,
    /// once the pointer is over the shade; this row is the route for a
    /// session being driven without one.
    UnlockMonitor,
    /// Opens the session menu, the way `LockScreen` opens the lock overlay.
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlEntry {
    pub kind: ControlKind,
    /// Slider position for Volume/Brightness; unused for toggles.
    pub percent: u8,
    /// Mute state for Volume, on/off for DoNotDisturb; unused otherwise.
    pub enabled: bool,
    /// Pre-rendered text for rows whose content is not derived from
    /// `percent`/`enabled`: media, network, Bluetooth, battery, and the
    /// power profile.
    pub label: String,
}

/// Everything the control center renders from. A struct rather than a long
/// positional argument list: rows come and go as hardware appears, and a
/// mis-ordered bool would silently light the wrong toggle.
#[derive(Debug, Clone, Copy, Default)]
pub struct ControlCenterInputs<'a> {
    /// Enable the Quickshell-inspired home surface. Kept opt-in at this pure
    /// constructor so focused unit tests can still build the legacy flat list.
    pub shell_hub: bool,
    pub notification_count: usize,
    /// `None` hides the route because clipboard history is disabled.
    pub clipboard_count: Option<usize>,
    /// Current wallpaper path, copied into a compact file-name status.
    pub wallpaper: Option<&'a str>,
    /// Current `appearance.ui_theme` id for the Theme hub badge.
    pub ui_theme: Option<&'a str>,
    pub status_bar: Option<BarControls>,
    pub media: Option<&'a crate::jwm::features::MediaState>,
    /// Percentage and mute state, when a working audio control exists.
    pub volume: Option<(u8, bool)>,
    pub brightness: Option<u8>,
    /// Audio output and input device names, when the sound server can switch
    /// devices at all. `amixer`-only sessions get no rows.
    pub audio_output: Option<&'a str>,
    pub audio_input: Option<&'a str>,
    /// The default microphone's mute flag, when it was ever read. The Input
    /// row swaps its microphone icon for the muted one while `Some(true)`;
    /// `Some(false)` and `None` draw the row the panel has always drawn.
    pub mic_muted: Option<bool>,
    pub battery: Option<&'a crate::jwm::features::BatteryState>,
    /// CPU, memory and throughput. Each row appears only when `/proc`
    /// answered for that one.
    pub resources: Option<&'a crate::jwm::features::ResourceState>,
    /// Wi-Fi state, when this machine has a radio to report on.
    pub network: Option<&'a crate::jwm::features::NetworkState>,
    /// Bluetooth state; the row is hidden without a controller.
    pub bluetooth: Option<&'a crate::jwm::features::BluetoothState>,
    /// Name of the active power profile, when this machine has profiles.
    pub power_profile: Option<&'a str>,
    pub night_light: bool,
    pub do_not_disturb: bool,
    /// Whether the idle policy is being held off.
    pub idle_inhibited: bool,
    /// Whether the monitor in use can be put behind a lock shade right now.
    /// False on a single-output session, on the last unlocked monitor, and
    /// without a compositor to draw the shade with.
    pub can_lock_monitor: bool,
    /// The most recently locked monitor, if any: the one the unlock row
    /// names and asks for.
    pub locked_monitor: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarControls {
    pub monitor: i32,
    pub position: xbar_core::placement::BarEdge,
    pub thickness: i32,
    pub padding: i32,
}

pub(crate) const SHELL_HUB_VISIBLE_LINES: usize = 18;

fn shell_hub_row_budget(logical_height: Option<f32>, font_px: f32) -> usize {
    let Some(height) = logical_height.filter(|h| h.is_finite() && *h > 0.0) else {
        return SHELL_HUB_VISIBLE_LINES;
    };
    let font = if font_px.is_finite() {
        font_px.clamp(8.0, 96.0)
    } else {
        18.0
    };
    // Reserve title, footer, card padding and dock before the rows.
    let row = (font * 1.4).ceil();
    let non_list = 3.0 * row + 46.0;
    (((height - non_list).max(0.0) / row).floor() as usize).clamp(1, SHELL_HUB_VISIBLE_LINES)
}

#[cfg(test)]
#[test]
fn shell_hub_height_budget_preserves_1x_and_bounds_compact_scaled_height() {
    assert_eq!(shell_hub_row_budget(None, 18.0), SHELL_HUB_VISIBLE_LINES);
    assert_eq!(shell_hub_row_budget(Some(384.0), 18.0), 10);
    assert_eq!(shell_hub_row_budget(Some(384.0), 25.0), 6);
    assert_eq!(shell_hub_row_budget(Some(32.0), 18.0), 1);
    assert_eq!(
        shell_hub_row_budget(Some(f32::INFINITY), 18.0),
        SHELL_HUB_VISIBLE_LINES
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlSection {
    Shell,
    NowPlaying,
    QuickSettings,
    SoundDisplay,
    System,
    Session,
}

impl ControlSection {
    const fn order(self) -> u8 {
        match self {
            Self::Shell => 0,
            Self::NowPlaying => 1,
            Self::QuickSettings => 2,
            Self::SoundDisplay => 3,
            Self::System => 4,
            Self::Session => 5,
        }
    }

    const fn heading(self) -> &'static str {
        match self {
            Self::Shell => "  \u{2500}\u{2500} SHELL",
            Self::NowPlaying => "  \u{2500}\u{2500} NOW PLAYING",
            Self::QuickSettings => "  \u{2500}\u{2500} QUICK SETTINGS",
            Self::SoundDisplay => "  \u{2500}\u{2500} SOUND & DISPLAY",
            Self::System => "  \u{2500}\u{2500} SYSTEM",
            Self::Session => "  \u{2500}\u{2500} SESSION",
        }
    }
}

fn control_section(kind: ControlKind) -> ControlSection {
    match kind {
        ControlKind::Shell(_) => ControlSection::Shell,
        ControlKind::Media => ControlSection::NowPlaying,
        ControlKind::Network
        | ControlKind::Bluetooth
        | ControlKind::NightLight
        | ControlKind::DoNotDisturb
        | ControlKind::Caffeine => ControlSection::QuickSettings,
        ControlKind::Volume
        | ControlKind::Brightness
        | ControlKind::BarPosition
        | ControlKind::BarThickness
        | ControlKind::BarPadding
        | ControlKind::AudioOutput
        | ControlKind::AudioInput => ControlSection::SoundDisplay,
        ControlKind::Battery
        | ControlKind::Cpu
        | ControlKind::Memory
        | ControlKind::NetworkThroughput
        | ControlKind::PowerProfile => ControlSection::System,
        ControlKind::LockScreen
        | ControlKind::LockMonitor
        | ControlKind::UnlockMonitor
        | ControlKind::Session => ControlSection::Session,
    }
}

type ShellHubRows = (
    Vec<String>,
    Option<usize>,
    Option<crate::backend::api::ScrollWindow>,
);

/// Render and hit-test must use the same visual interval, including the
/// section headers. A short logical viewport may display fewer rows.
fn shell_hub_window(total: usize, selected: usize, limit: usize) -> std::ops::Range<usize> {
    let visible = limit.max(1).min(total);
    let start = selected.saturating_sub(visible / 2).min(total - visible);
    start..start + visible
}

fn shell_hub_rows(
    entries: &[ControlEntry],
    selected: usize,
    armed: bool,
    limit: usize,
) -> ShellHubRows {
    if entries.is_empty() {
        return (Vec::new(), None, None);
    }

    let selected = selected.min(entries.len() - 1);
    let mut all = Vec::with_capacity(entries.len() + 6);
    let mut previous_section = None;
    let mut selected_visual = 0;

    for (index, entry) in entries.iter().enumerate() {
        let section = control_section(entry.kind);
        if previous_section != Some(section) {
            all.push(section.heading().to_string());
            previous_section = Some(section);
        }

        if index == selected {
            selected_visual = all.len();
        }
        let row = SystemUiState::control_row_text(entry);
        all.push(if armed && index == selected {
            format!("{row}   \u{2190} Enter to confirm")
        } else {
            row
        });
    }

    let total = all.len();
    let window = shell_hub_window(total, selected_visual, limit);
    let start = window.start;
    let items: Vec<String> = all.into_iter().skip(start).take(window.len()).collect();
    let scroll = crate::backend::api::ScrollWindow {
        first: start,
        visible: items.len(),
        total,
    };
    (items, Some(selected_visual - start), Some(scroll))
}

fn shell_hub_entry_at_visible_row(
    entries: &[ControlEntry],
    selected: usize,
    visible_row: usize,
    limit: usize,
) -> Option<usize> {
    if entries.is_empty() {
        return None;
    }
    let selected = selected.min(entries.len() - 1);
    let mut previous_section = None;
    let mut total = 0usize;
    let mut selected_visual = 0;
    for (index, entry) in entries.iter().enumerate() {
        let section = control_section(entry.kind);
        if previous_section != Some(section) {
            total += 1;
            previous_section = Some(section);
        }
        if index == selected {
            selected_visual = total;
        }
        total += 1;
    }
    let window = shell_hub_window(total, selected_visual, limit);
    if visible_row >= window.len() {
        return None;
    }
    let wanted = window.start + visible_row;

    previous_section = None;
    let mut visual = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        let section = control_section(entry.kind);
        if previous_section != Some(section) {
            if visual == wanted {
                return None;
            }
            visual += 1;
            previous_section = Some(section);
        }
        if visual == wanted {
            return Some(index);
        }
        visual += 1;
    }
    None
}

/// Whether activating this row needs a second Enter to confirm.
///
/// The test is not "is this destructive" but "can the user undo it with the
/// input they have left". Switching Bluetooth off on a machine driven by a
/// Bluetooth keyboard removes the very keys needed to switch it back on, so
/// turning it *off* confirms; turning it on never does. Everything else in
/// the panel is either recoverable from the keyboard or has its own
/// confirmation further in (the session menu).
#[must_use]
pub fn needs_confirmation(kind: ControlKind, currently_enabled: bool) -> bool {
    matches!(kind, ControlKind::Bluetooth) && currently_enabled
}

impl ControlEntry {
    fn simple(kind: ControlKind, percent: u8, enabled: bool) -> Self {
        Self {
            kind,
            percent,
            enabled,
            label: String::new(),
        }
    }
}

/// Private-use codepoints in a fallback font may be unrelated symbols.
/// Only use the icon row when the configured font supplies its decorations.
fn wifi_icons_available() -> bool {
    let cfg = crate::config::CONFIG.load();
    ['\u{f1eb}', '\u{f012}', '\u{f023}', '\u{f00c}']
        .into_iter()
        .all(|ch| {
            crate::backend::compositor_font::configured_ui_font_covers(cfg.system_ui_font(), ch)
        })
}

fn wifi_picker_row(network: &super::WifiNetwork, icons: bool) -> String {
    if icons {
        return super::connectivity::picker_row(network);
    }
    let ssid = super::connectivity::display_ssid(&network.ssid);
    let security = if network.is_open() { "Open" } else { "Secured" };
    let connected = if network.in_use {
        "  ·  Connected"
    } else {
        ""
    };
    format!("{ssid}  ·  {}%  ·  {security}{connected}", network.signal)
}

/// Name the network a passphrase is being asked for.
///
/// The picker's row key is the byte-exact SSID — the join key handed to
/// `nmcli`, not a label — so it goes through the same paint-time filter the
/// picker row uses instead of reaching the screen as stored. A key that is
/// gone, or that is nothing but control bytes, leaves the question with no
/// subject at all; both fall back to the generic word rather than to a blank.
#[must_use]
fn passphrase_prompt_subject(key: Option<&str>) -> String {
    let shown = key.map_or_else(
        String::new,
        crate::jwm::features::connectivity::display_ssid,
    );
    if shown.is_empty() {
        "network".to_string()
    } else {
        shown
    }
}

/// Render a 20-cell slider bar, e.g. `█████████░░░░░░░░░░░`.
fn slider_bar(percent: u8) -> String {
    const CELLS: usize = 20;
    let filled = (usize::from(percent.min(100)) * CELLS + 50) / 100;
    let mut bar = String::with_capacity(CELLS * 3);
    for cell in 0..CELLS {
        bar.push(if cell < filled {
            '\u{2588}'
        } else {
            '\u{2591}'
        });
    }
    bar
}

/// Transparent margin the text rasterizer leaves around every texture
/// (`compositor_font::TEXT_PAD`). `measure_ui_text_width` includes it twice,
/// so it comes back out when a measured width becomes a glyph offset.
const TEXT_PAD: f32 = 2.0;

/// Pointer counterparts of mute vs device-picker on the Audio Input row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioInputClick {
    /// The microphone glyph — twin of `m` / `XF86AudioMicMute`.
    ToggleMute,
    /// Anywhere else on the row — twin of Return (open the input picker).
    OpenPicker,
}

/// Whether a press at `text_x_px` on the Audio Input row hits the microphone
/// icon (toggle mute) or the rest of the row (device picker).
///
/// `measure` is the panel font's advance in px (same probe as the slider and
/// media hit-tests); `TEXT_PAD` cancels the texture margin baked into those
/// measurements so the zone starts where the drawn glyph starts. The icon is
/// the same resolved glyph that the control center paints.
#[must_use]
pub fn audio_input_click_action(
    text_x_px: f32,
    measure: impl Fn(&str) -> f32,
    icon: &str,
) -> AudioInputClick {
    if !text_x_px.is_finite() {
        return AudioInputClick::OpenPicker;
    }
    let icon_start = measure("") - TEXT_PAD;
    let icon_end = measure(icon) - TEXT_PAD;
    if text_x_px >= icon_start && text_x_px < icon_end {
        AudioInputClick::ToggleMute
    } else {
        AudioInputClick::OpenPicker
    }
}

/// Resolve hit-tested decorations against the configured primary font only.
/// A time-bounded system-font probe must not move an input boundary.
fn audio_icon_for_font(
    icon: &'static str,
    fallback: &'static str,
    font_description: &str,
) -> &'static str {
    if icon.chars().next().is_some_and(|ch| {
        crate::backend::compositor_font::configured_ui_font_covers(font_description, ch)
    }) {
        icon
    } else {
        fallback
    }
}

pub(crate) fn control_center_mic_icon(muted: Option<bool>, font_description: &str) -> &'static str {
    let (icon, fallback) = if muted == Some(true) {
        ("\u{f131}", "x")
    } else {
        ("\u{f130}", "M")
    };
    audio_icon_for_font(icon, fallback, font_description)
}

/// Only replace decorations on known control-center audio row prefixes.
pub(crate) fn use_control_center_audio_fallback(row: &mut String, font_description: &str) {
    let (icon, resolved) = if row.starts_with("\u{f028}  Volume ") {
        (
            "\u{f028}",
            audio_icon_for_font("\u{f028}", "+", font_description),
        )
    } else if row.starts_with("\u{f026}  Volume ") {
        (
            "\u{f026}",
            audio_icon_for_font("\u{f026}", "x", font_description),
        )
    } else if row.starts_with("\u{f028}  Output ") {
        (
            "\u{f028}",
            audio_icon_for_font("\u{f028}", ">", font_description),
        )
    } else if row.starts_with("\u{f130}  Input ") {
        ("\u{f130}", control_center_mic_icon(None, font_description))
    } else if row.starts_with("\u{f131}  Input ") {
        (
            "\u{f131}",
            control_center_mic_icon(Some(true), font_description),
        )
    } else {
        return;
    };
    if icon != resolved {
        row.replace_range(..icon.len(), resolved);
    }
}

/// The (prefix, bar, suffix) a slider row is drawn from. Pointer positioning
/// measures these pieces, so they must stay exactly what
/// [`SystemUiState::control_row_text`] joins and draws.
fn slider_row_parts(
    kind: ControlKind,
    percent: u8,
    enabled: bool,
) -> Option<(String, String, String)> {
    match kind {
        ControlKind::Volume => {
            let icon = if enabled {
                "\u{f026}" // fa-volume-off (muted)
            } else {
                "\u{f028}" // fa-volume-up
            };
            let value = if enabled {
                "  mute".to_string()
            } else {
                format!("{percent:>4}%")
            };
            Some((
                format!("{icon}  Volume       "),
                slider_bar(if enabled { 0 } else { percent }),
                format!("  {value}"),
            ))
        }
        ControlKind::Brightness => Some((
            "\u{f185}  Brightness   ".to_string(),
            slider_bar(percent),
            format!("  {percent:>4}%"),
        )),
        _ => None,
    }
}

/// Use the same brightness prefix for drawing and hit testing. Substituting
/// only the visible glyph moves the painted start relative to pointer mapping.
pub(crate) fn use_brightness_icon_fallback(row: &mut String, font_description: &str) {
    apply_brightness_icon_fallback(row, |ch| {
        crate::backend::compositor_font::configured_ui_font_covers(font_description, ch)
    });
}

fn apply_brightness_icon_fallback(row: &mut String, has_glyph: impl FnOnce(char) -> bool) {
    const ICON: char = '\u{f185}';
    if row.starts_with("\u{f185}  Brightness   ") && !has_glyph(ICON) {
        row.replace_range(..ICON.len_utf8(), "*");
    }
}

#[test]
fn brightness_icon_fallback_only_rewrites_owned_prefix() {
    let mut full = slider_row_text(ControlKind::Brightness, 80, false);
    let (mut prefix, bar, suffix) = slider_row_parts(ControlKind::Brightness, 80, false).unwrap();
    apply_brightness_icon_fallback(&mut full, |_| false);
    apply_brightness_icon_fallback(&mut prefix, |_| false);
    assert!(full.starts_with("*  Brightness   "));
    assert_eq!(full, format!("{prefix}{bar}{suffix}"));

    let mut supported = slider_row_text(ControlKind::Brightness, 20, false);
    let original = supported.clone();
    apply_brightness_icon_fallback(&mut supported, |ch| ch == '\u{f185}');
    assert_eq!(supported, original);

    let mut other = "\u{f185}  user filename?".to_owned();
    apply_brightness_icon_fallback(&mut other, |_| panic!("unexpected lookup"));
    assert_eq!(other, "\u{f185}  user filename?");
}

/// The row a slider draws: prefix, bar and suffix joined. Empty for
/// non-slider kinds, which [`SystemUiState::control_row_text`] never asks.
fn slider_row_text(kind: ControlKind, percent: u8, enabled: bool) -> String {
    let Some((prefix, bar, suffix)) = slider_row_parts(kind, percent, enabled) else {
        return String::new();
    };
    format!("{prefix}{bar}{suffix}")
}

/// Return the exact font-measured rail span shared by pointer math and
/// later optional Glass presentation. Keep this valid without icon fonts.
fn slider_track_span(
    kind: ControlKind,
    percent: u8,
    enabled: bool,
    font_description: &str,
    pixel_size: f32,
) -> Option<(f32, f32)> {
    let (mut prefix, bar, _) = slider_row_parts(kind, percent, enabled)?;
    if kind == ControlKind::Brightness {
        use_brightness_icon_fallback(&mut prefix, font_description);
    } else if kind == ControlKind::Volume {
        use_control_center_audio_fallback(&mut prefix, font_description);
    }
    let measure = |text: &str| {
        crate::backend::compositor_font::measure_ui_text_width(text, font_description, pixel_size)
            as f32
    };
    let bar_start = measure(&prefix) - TEXT_PAD;
    let bar_span = measure(&bar) - 2.0 * TEXT_PAD;
    (bar_span > 0.0).then_some((bar_start, bar_span))
}

/// The percent a pointer at `text_x` sets on a slider.
///
/// `text_x` is the pointer's offset into the row's text texture. The bar's
/// geometry there is measured, never derived from cell counts: it starts at
/// `measure(prefix) − TEXT_PAD` and spans `measure(bar) − 2·TEXT_PAD`, where
/// the measured strings are the exact ones [`SystemUiState::control_row_text`]
/// drew (a muted Volume row's bar is the all-empty one). With `clamp` off, a
/// position outside the bar is `None`, so a press on the row's icon, label or
/// value keeps the row's ordinary click; with it on, such positions peg to
/// the near end, which is what a drag holding the slider wants.
#[must_use]
fn slider_value_from_x(
    kind: ControlKind,
    percent: u8,
    enabled: bool,
    text_x: f32,
    font_description: &str,
    pixel_size: f32,
    clamp: bool,
) -> Option<u8> {
    let (bar_start, bar_span) =
        slider_track_span(kind, percent, enabled, font_description, pixel_size)?;
    let offset = text_x - bar_start;
    if !clamp && !(0.0..=bar_span).contains(&offset) {
        return None;
    }
    Some(((offset / bar_span).clamp(0.0, 1.0) * 100.0).round() as u8)
}

/// The chip a pointer at `text_x` names on a notification action strip, when
/// it lands on one.
///
/// `text_x` is the pointer's offset into the strip row's text texture. The
/// chips' geometry there is measured, never derived from character counts:
/// chip `i` starts where the glyphs drawn before it end —
/// `measure(drawn) − TEXT_PAD` — and spans its own glyphs, with `drawn`
/// rebuilt from the exact pieces
/// [`crate::jwm::features::notifications::action_strip`] joins (the cursor's
/// check mark included). The gutter and the gaps between chips name nothing,
/// so a press there keeps its fallback rather than firing a neighbor it
/// missed.
#[must_use]
fn notification_chip_at_x(
    parts: &crate::jwm::features::notifications::ActionStripParts,
    text_x: f32,
    font_description: &str,
    pixel_size: f32,
) -> Option<usize> {
    let measure = |text: &str| {
        crate::backend::compositor_font::measure_ui_text_width(text, font_description, pixel_size)
            as f32
    };
    let mut drawn = parts.gutter.clone();
    for (index, chip) in parts.chips.iter().enumerate() {
        let start = measure(&drawn) - TEXT_PAD;
        drawn.push_str(chip);
        let end = measure(&drawn) - TEXT_PAD;
        if (start..=end).contains(&text_x) {
            return Some(index);
        }
        drawn.push_str(parts.gap);
    }
    None
}

impl Clone for SystemUiState {
    fn clone(&self) -> Self {
        match self {
            Self::Inactive => Self::Inactive,
            Self::LayoutPicker(picker) => Self::LayoutPicker(picker.clone()),
            Self::TagsOverview(overview) => Self::TagsOverview(overview.clone()),
            Self::Launcher {
                list_scroll,
                row_limit,
                query,
                entries,
                windows,
                sessions,
                scenes,
                controls,
                matches,
                selected,
                usage,
                inline,
                indexing,
                restore_targets,
                ..
            } => Self::Launcher {
                list_scroll: *list_scroll,
                row_limit: *row_limit,
                query: query.clone(),
                query_history: Default::default(),
                entries: Arc::clone(entries),
                windows: windows.clone(),
                sessions: sessions.clone(),
                scenes: scenes.clone(),
                controls: controls.clone(),
                matches: matches.clone(),
                selected: *selected,
                usage: usage.clone(),
                inline: inline.clone(),
                indexing: *indexing,
                restore_targets: restore_targets.clone(),
            },
            Self::Info {
                list_scroll,
                title,
                lines,
                scope,
                query,
                matches,
                offset,
                visible_rows,
                ..
            } => Self::Info {
                visible_rows: *visible_rows,
                list_scroll: *list_scroll,
                title: title.clone(),
                lines: lines.clone(),
                scope: *scope,
                query: query.clone(),
                query_history: Default::default(),
                matches: matches.clone(),
                offset: *offset,
            },
            Self::MonitorLayout {
                entries,
                selected,
                reference,
                message,
            } => Self::MonitorLayout {
                entries: entries.clone(),
                selected: *selected,
                reference: *reference,
                message: message.clone(),
            },
            // Never duplicate credentials into another allocation.
            Self::Locked {
                scope,
                message,
                clock,
                date,
                caps_lock,
                now_playing,
                ..
            } => Self::Locked {
                scope: *scope,
                password: String::new(),
                message: message.clone(),
                clock: clock.clone(),
                date: date.clone(),
                caps_lock: *caps_lock,
                // A render-time snapshot draws what the original draws, so
                // the display rows ride along…
                now_playing: now_playing.clone(),
                // …but no in-flight authentication: the worker's
                // answer belongs to the state that asked for it.
                auth: AuthAttempt::Idle,
            },
            Self::ControlCenter {
                entries,
                selected,
                armed,
                shell_hub,
                visible_lines,
                grid,
                search,
                launcher_return,
            } => Self::ControlCenter {
                entries: entries.clone(),
                selected: *selected,
                armed: *armed,
                shell_hub: *shell_hub,
                visible_lines: *visible_lines,
                grid: grid.clone(),
                search: search.as_deref().map(HubSearch::snapshot),
                launcher_return: launcher_return.clone(),
            },
            Self::ListPanel {
                list_scroll,
                row_limit,
                kind,
                rows,
                source_rows,
                notice_scope,
                clipboard_selection,
                row_icons,
                selected,
                message,
                prompt,
                query,
                empty,
                ..
            } => Self::ListPanel {
                list_scroll: *list_scroll,
                row_limit: *row_limit,
                kind: *kind,
                rows: rows.clone(),
                source_rows: source_rows.clone(),
                notice_scope: notice_scope.clone(),
                clipboard_selection: clipboard_selection.clone(),
                row_icons: row_icons.clone(),
                selected: *selected,
                message: message.clone(),
                // Never duplicate a passphrase or PIN into another allocation.
                prompt: prompt.as_ref().map(PromptKind::redacted_clone),
                query: query.clone(),
                query_history: Default::default(),
                empty: empty.clone(),
            },
            Self::Calendar {
                view,
                clock,
                overview,
                preferred_day,
                anchor,
                copied,
            } => Self::Calendar {
                overview: *overview,
                preferred_day: *preferred_day,
                anchor: *anchor,
                copied: *copied,
                view: *view,
                clock: clock.clone(),
            },
            Self::SessionMenu {
                entries,
                selected,
                armed,
            } => Self::SessionMenu {
                entries: entries.clone(),
                selected: *selected,
                armed: *armed,
            },
        }
    }
}

/// The lock screen's clock row: `15:42`, zero-padded and 24-hour — the same
/// convention the calendar card's `clock_line` uses (the shell hardcodes one
/// format rather than following a locale setting).
fn lock_clock_line(now: &chrono::NaiveDateTime) -> String {
    now.format("%H:%M").to_string()
}

/// The lock screen's date row: `Monday, 27 July 2026`, spelled out like the
/// calendar card's date (chrono's `%A`/`%B` are always English, as are the
/// calendar's own name tables).
fn lock_date_line(now: &chrono::NaiveDateTime) -> String {
    now.format("%A, %-d %B %Y").to_string()
}

impl SystemUiState {
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Inactive)
    }

    /// Stable IPC / status name for the open panel, or `None` when inactive.
    pub fn panel_kind(&self) -> Option<&'static str> {
        Some(match self {
            Self::Inactive => return None,
            Self::Launcher { .. } => "launcher",
            Self::Info { .. } => "keybindings",
            Self::LayoutPicker(_) => "layout_picker",
            Self::TagsOverview(_) => "tags_overview",
            Self::MonitorLayout { .. } => "monitor_layout",
            Self::Locked {
                scope: LockScope::Session,
                ..
            } => "lock_screen",
            Self::Locked {
                scope: LockScope::Monitor(_),
                ..
            } => "monitor_lock",
            Self::ControlCenter { .. } => "control_center",
            Self::ListPanel { kind, .. } => match kind {
                ListKind::Notifications(_) | ListKind::NotificationSearch(_) => {
                    "notification_center"
                }
                ListKind::Clipboard => "clipboard_picker",
                ListKind::Wifi => "wifi_picker",
                ListKind::Bluetooth => "bluetooth_picker",
                ListKind::Wallpaper { .. } => "wallpaper_picker",
                ListKind::Theme | ListKind::Appearance { .. } => "theme_picker",
                ListKind::Workscene => "workscene_preview",
                ListKind::AudioOutput => "audio_output_picker",
                ListKind::AudioInput => "audio_input_picker",
                ListKind::MediaPlayers => "media_players",
                ListKind::LiveActivities { .. } => "live_activities",
                ListKind::Music => "music_player",
                ListKind::Video => "video_player",
                ListKind::WindowSwitcher
                | ListKind::ApplicationSwitcher
                | ListKind::SwitcherCards { .. } => "window_switcher",
            },
            Self::Calendar { .. } => "calendar",
            Self::SessionMenu { .. } => "session_menu",
        })
    }

    /// Only panels that close on this Escape can own its release. A lock or
    /// a different panel must never inherit a pending dismissal.
    pub(crate) fn escape_release_owner(&self) -> Option<&'static str> {
        if self.search_query().is_some()
            || self.is_calendar()
            || self.is_notification_center()
            || self.shell_hub_uses_output_scale()
        {
            self.panel_kind()
        } else {
            None
        }
    }

    pub fn is_locked(&self) -> bool {
        matches!(self, Self::Locked { .. })
    }

    /// What the lock card on screen is locking, if one is on screen.
    pub fn lock_scope(&self) -> Option<LockScope> {
        match self {
            Self::Locked { scope, .. } => Some(*scope),
            _ => None,
        }
    }

    /// The monitor whose shade the card on screen would lift. `None` for the
    /// session lock and for every other panel — the two cases that must not
    /// be mistaken for each other, which is why callers ask this rather than
    /// reading [`Self::is_locked`] and guessing.
    pub fn monitor_lock_target(&self) -> Option<i32> {
        self.lock_scope().and_then(LockScope::monitor)
    }

    /// Whether the card on screen is the session lock — the one no key takes
    /// back off.
    pub fn is_session_lock(&self) -> bool {
        matches!(
            self,
            Self::Locked {
                scope: LockScope::Session,
                ..
            }
        )
    }

    pub fn is_monitor_layout(&self) -> bool {
        matches!(self, Self::MonitorLayout { .. })
    }

    pub fn is_layout_picker(&self) -> bool {
        matches!(self, Self::LayoutPicker(_))
    }

    pub fn layout_picker(&self) -> Option<&crate::jwm::features::LayoutPickerState> {
        match self {
            Self::LayoutPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn layout_picker_mut(&mut self) -> Option<&mut crate::jwm::features::LayoutPickerState> {
        match self {
            Self::LayoutPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub fn is_tags_overview(&self) -> bool {
        matches!(self, Self::TagsOverview(_))
    }

    pub fn tags_overview(&self) -> Option<&crate::jwm::features::TagsOverviewState> {
        match self {
            Self::TagsOverview(overview) => Some(overview),
            _ => None,
        }
    }

    pub fn tags_overview_mut(&mut self) -> Option<&mut crate::jwm::features::TagsOverviewState> {
        match self {
            Self::TagsOverview(overview) => Some(overview),
            _ => None,
        }
    }

    pub fn cancel(&mut self) {
        match self {
            Self::Locked { password, .. } => wipe_secret(password),
            Self::ListPanel {
                prompt: Some(prompt),
                ..
            } => prompt.wipe(),
            _ => {}
        }
        *self = Self::Inactive;
    }

    pub fn open_launcher(
        entries: Arc<[LaunchEntry]>,
        windows: Vec<crate::jwm::features::launcher::WindowEntry>,
        indexing: bool,
    ) -> Self {
        Self::open_launcher_with_scenes(entries, windows, indexing, Vec::new(), Vec::new(), None)
    }

    pub(crate) fn open_launcher_with_scenes(
        entries: Arc<[LaunchEntry]>,
        windows: Vec<crate::jwm::features::launcher::WindowEntry>,
        indexing: bool,
        scenes: Vec<super::workscenes::Workscene>,
        controls: Vec<LauncherControl>,
        back: Option<Box<LauncherReturn>>,
    ) -> Self {
        let (query, usage, target) = if let Some(back) = back {
            (back.query, back.usage, Some(back.control))
        } else {
            (String::new(), super::launcher::UsageStore::load(), None)
        };
        let mut state = Self::Launcher {
            list_scroll: None,
            row_limit: None,
            query,
            query_history: Default::default(),
            entries,
            windows,
            sessions: Vec::new(),
            scenes,
            controls,
            matches: Vec::new(),
            selected: 0,
            usage,
            inline: None,
            indexing,
            restore_targets: None,
        };
        // An empty query is not "no ranking": it is the moment the ranking
        // matters most, because the top row is one keystroke from launching.
        state.refresh_matches();
        if let Some(target) = target
            && let Self::Launcher {
                matches, selected, ..
            } = &mut state
        {
            *selected = matches
                .iter()
                .position(|row| *row == LauncherRow::Control(target))
                .unwrap_or(usize::MAX);
        }
        state
    }

    /// Reuse window search without allowing calculator, commands or app rows.
    pub fn open_restore_preview(
        windows: Vec<crate::jwm::features::launcher::WindowEntry>,
        targets: Vec<(u64, crate::core::models::ClientKey)>,
    ) -> Self {
        let mut state = Self::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: Arc::from([]),
            windows: windows
                .into_iter()
                .filter(|window| window.minimized)
                .collect(),
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            usage: Default::default(),
            inline: None,
            indexing: false,
            restore_targets: Some(targets),
        };
        state.refresh_matches();
        state
    }

    pub fn is_restore_preview(&self) -> bool {
        matches!(
            self,
            Self::Launcher {
                restore_targets: Some(_),
                ..
            }
        )
    }

    /// `Some(None)` rejects a stale or absent selection, never falls back.
    pub fn restore_preview_target(&self) -> Option<Option<crate::core::models::ClientKey>> {
        let Self::Launcher {
            restore_targets: Some(targets),
            ..
        } = self
        else {
            return None;
        };
        Some(self.selected_window().and_then(|id| {
            targets
                .iter()
                .find(|(window, _)| *window == id)
                .map(|(_, key)| *key)
        }))
    }

    /// Keep a live snapshot for the next edit even when this query only
    /// shows applications or a command. Return whether the panel needs paint.
    pub(super) fn update_launcher_window(&mut self, index: usize, updated: WindowEntry) -> bool {
        self.update_launcher_windows([(index, updated)])
    }

    pub(super) fn update_launcher_windows(
        &mut self,
        changes: impl IntoIterator<Item = (usize, WindowEntry)>,
    ) -> bool {
        let Self::Launcher {
            windows,
            query,
            inline,
            restore_targets,
            matches,
            ..
        } = self
        else {
            return false;
        };
        let mode = if restore_targets.is_some() {
            QueryMode::Restore(lowercase_key(query.trim()))
        } else {
            super::launcher::parse_query(query)
        };
        let mut repaint = false;
        let mut rerank = false;
        for (index, updated) in changes {
            let Some(current) = windows.get_mut(index) else {
                continue;
            };
            if current.id != updated.id
                || current.client_key != updated.client_key
                || (restore_targets.is_some() && !updated.minimized)
                || *current == updated
            {
                continue;
            }
            let old = std::mem::replace(current, updated);
            if inline.is_some() || rerank {
                continue;
            }
            rerank = match &mode {
                QueryMode::Restore(needle) | QueryMode::Windows(needle) => !needle.is_empty(),
                QueryMode::Search(needle) if !needle.is_empty() => {
                    super::launcher::mixed_window_score_changed(needle, &old, current)
                }
                _ => false,
            };
            repaint |= matches.contains(&LauncherRow::Window(index));
        }
        if !rerank {
            return repaint;
        }
        self.refresh_launcher_matches(RefreshSource::Windows);
        true
    }

    /// Swap in the worker's immutable catalog. A refresh on a different
    /// provider only updates the backing store for the next query edit.
    pub fn set_launcher_entries(&mut self, new_entries: Arc<[LaunchEntry]>) -> bool {
        let Self::Launcher {
            entries,
            indexing,
            query,
            restore_targets: None,
            ..
        } = self
        else {
            return false;
        };
        let previous = std::mem::replace(entries, new_entries);
        *indexing = false;
        if matches!(
            super::launcher::parse_query(query),
            QueryMode::Search(_) | QueryMode::Apps(_) | QueryMode::Pinned(_)
        ) {
            self.refresh_launcher_matches(RefreshSource::Catalog(&previous));
        }
        true
    }

    pub fn is_agent_session_picker(&self) -> bool {
        matches!(self, Self::Launcher {query,..} if matches!(super::launcher::parse_query(query), super::launcher::QueryMode::Sessions(_)))
    }

    pub fn is_launcher(&self) -> bool {
        matches!(self, Self::Launcher { .. })
    }

    pub fn lock() -> Self {
        Self::locked_at(chrono::Local::now().naive_local())
    }

    /// The unlock prompt for one monitor's lock shade. Same card, same
    /// password; only the boundary differs (see [`LockScope`]).
    pub fn monitor_lock(monitor: i32) -> Self {
        Self::scoped_lock_at(
            LockScope::Monitor(monitor),
            chrono::Local::now().naive_local(),
        )
    }

    /// The lock screen with its clock and date rows captured at `now`, so the
    /// first paint already shows the current minute. Split from [`Self::lock`]
    /// so tests can pin the wall clock.
    pub fn locked_at(now: chrono::NaiveDateTime) -> Self {
        Self::scoped_lock_at(LockScope::Session, now)
    }

    /// [`Self::locked_at`] for either scope.
    pub fn scoped_lock_at(scope: LockScope, now: chrono::NaiveDateTime) -> Self {
        Self::Locked {
            scope,
            password: String::new(),
            message: String::new(),
            clock: lock_clock_line(&now),
            date: lock_date_line(&now),
            caps_lock: false,
            now_playing: None,
            auth: AuthAttempt::Idle,
        }
    }

    /// Build the control center from the currently available controls.
    /// Volume/brightness rows appear only when a working control exists.
    pub fn control_center(inputs: &ControlCenterInputs<'_>) -> Self {
        let ControlCenterInputs {
            shell_hub,
            notification_count,
            clipboard_count,
            wallpaper,
            ui_theme,
            status_bar,
            media,
            volume,
            brightness,
            audio_output,
            audio_input,
            mic_muted,
            battery,
            resources,
            network,
            bluetooth,
            power_profile,
            night_light,
            do_not_disturb,
            idle_inhibited,
            can_lock_monitor,
            locked_monitor,
        } = *inputs;
        let mut entries = Vec::new();
        if shell_hub {
            entries.push(ControlEntry {
                kind: ControlKind::Shell(ShellHubRoute::Applications),
                percent: 0,
                enabled: false,
                label: ShellHubRoute::Applications.row(None, None),
            });
            entries.push(ControlEntry {
                kind: ControlKind::Shell(ShellHubRoute::Notifications),
                percent: 0,
                enabled: false,
                label: ShellHubRoute::Notifications.row(Some(notification_count), None),
            });
            if let Some(count) = clipboard_count {
                entries.push(ControlEntry {
                    kind: ControlKind::Shell(ShellHubRoute::Clipboard),
                    percent: 0,
                    enabled: false,
                    label: ShellHubRoute::Clipboard.row(Some(count), None),
                });
            }
            entries.push(ControlEntry {
                kind: ControlKind::Shell(ShellHubRoute::Calendar),
                percent: 0,
                enabled: false,
                label: ShellHubRoute::Calendar.row(None, None),
            });
            entries.push(ControlEntry {
                kind: ControlKind::Shell(ShellHubRoute::Wallpaper),
                percent: 0,
                enabled: false,
                label: ShellHubRoute::Wallpaper.row(None, wallpaper),
            });
            // Theme follows Wallpaper in the Shell section (appearance pair).
            entries.push(ControlEntry {
                kind: ControlKind::Shell(ShellHubRoute::Theme),
                percent: 0,
                enabled: false,
                label: ShellHubRoute::Theme.row(None, ui_theme),
            });
            for route in [
                ShellHubRoute::RemoteControl,
                ShellHubRoute::Music,
                ShellHubRoute::Video,
            ] {
                entries.push(ControlEntry {
                    kind: ControlKind::Shell(route),
                    percent: 0,
                    enabled: false,
                    label: route.row(None, None),
                });
            }
        }
        if let Some(media) = media {
            entries.push(ControlEntry {
                kind: ControlKind::Media,
                percent: 0,
                enabled: media.status == crate::jwm::features::PlaybackStatus::Playing,
                label: crate::jwm::features::media::control_row(media),
            });
        }
        if let Some(bar) = status_bar {
            for (kind, label) in [
                (
                    ControlKind::BarPosition,
                    format!(
                        "\u{f108}  Bar edge · screen {}     [ {} ]",
                        bar.monitor,
                        bar.position.as_str()
                    ),
                ),
                (
                    ControlKind::BarThickness,
                    format!("\u{f07d}  Bar size · all screens    {} px", bar.thickness),
                ),
                (
                    ControlKind::BarPadding,
                    format!("\u{f065}  Bar margin · all screens  {} px", bar.padding),
                ),
            ] {
                entries.push(ControlEntry {
                    kind,
                    percent: 0,
                    enabled: false,
                    label,
                });
            }
        }
        if let Some((percent, muted)) = volume {
            entries.push(ControlEntry::simple(ControlKind::Volume, percent, muted));
        }
        if let Some(percent) = brightness {
            entries.push(ControlEntry::simple(
                ControlKind::Brightness,
                percent,
                false,
            ));
        }
        for (kind, name) in [
            (ControlKind::AudioOutput, audio_output),
            (ControlKind::AudioInput, audio_input),
        ] {
            if let Some(name) = name {
                entries.push(ControlEntry {
                    kind,
                    percent: 0,
                    enabled: false,
                    label: format!(
                        "{}  {name}",
                        match kind {
                            ControlKind::AudioOutput => "\u{f028}  Output      ",
                            // A muted microphone wears the slashed icon the
                            // OSD uses; unmuted — and never-read — keep the
                            // row byte-for-byte what it has always been.
                            _ if mic_muted == Some(true) => "\u{f131}  Input       ",
                            _ => "\u{f130}  Input       ",
                        }
                    ),
                });
            }
        }
        if let Some(network) = network {
            entries.push(ControlEntry {
                kind: ControlKind::Network,
                percent: network.signal.unwrap_or(0),
                enabled: network.wifi_enabled,
                label: crate::jwm::features::connectivity::network_row(network),
            });
        }
        if let Some(bluetooth) = bluetooth.filter(|state| state.present) {
            entries.push(ControlEntry {
                kind: ControlKind::Bluetooth,
                percent: 0,
                enabled: bluetooth.powered,
                label: crate::jwm::features::connectivity::bluetooth_row(bluetooth),
            });
        }
        if let Some(battery) = battery {
            entries.push(ControlEntry {
                kind: ControlKind::Battery,
                percent: battery.percent,
                enabled: matches!(battery.status, crate::jwm::features::ChargeStatus::Charging),
                label: crate::jwm::features::power::control_row(battery),
            });
        }
        if let Some(resources) = resources {
            use crate::jwm::features::resources as res;
            if resources.cpu_present {
                entries.push(ControlEntry {
                    kind: ControlKind::Cpu,
                    // Nothing draws a slider for these, and a value nobody
                    // renders is a value that goes stale.
                    percent: 0,
                    enabled: false,
                    label: res::cpu_row(resources.cpu_percent),
                });
            }
            if let Some(memory) = resources.memory {
                entries.push(ControlEntry {
                    kind: ControlKind::Memory,
                    percent: 0,
                    enabled: false,
                    label: res::memory_row(memory),
                });
            }
            if resources.net_present {
                entries.push(ControlEntry {
                    kind: ControlKind::NetworkThroughput,
                    percent: 0,
                    enabled: false,
                    label: res::throughput_row(resources.throughput),
                });
            }
        }
        if let Some(profile) = power_profile {
            entries.push(ControlEntry {
                kind: ControlKind::PowerProfile,
                percent: 0,
                enabled: false,
                label: crate::jwm::features::power::profile_row(profile),
            });
        }
        entries.push(ControlEntry::simple(
            ControlKind::NightLight,
            0,
            night_light,
        ));
        entries.push(ControlEntry::simple(
            ControlKind::DoNotDisturb,
            0,
            do_not_disturb,
        ));
        entries.push(ControlEntry::simple(
            ControlKind::Caffeine,
            0,
            idle_inhibited,
        ));
        entries.push(ControlEntry::simple(ControlKind::LockScreen, 0, false));
        if can_lock_monitor {
            entries.push(ControlEntry::simple(ControlKind::LockMonitor, 0, false));
        }
        if let Some(monitor) = locked_monitor {
            entries.push(ControlEntry {
                kind: ControlKind::UnlockMonitor,
                percent: 0,
                enabled: false,
                label: format!("\u{f3c1}  Unlock Monitor {monitor}\u{2026}"),
            });
        }
        entries.push(ControlEntry::simple(ControlKind::Session, 0, false));
        if shell_hub {
            // A stable section sort keeps hardware-dependent rows grouped
            // without changing their order inside a group.
            entries.sort_by_key(|entry| control_section(entry.kind).order());
        }
        Self::ControlCenter {
            entries,
            selected: 0,
            armed: false,
            shell_hub,
            visible_lines: SHELL_HUB_VISIBLE_LINES,
            grid: None,
            search: None,
            launcher_return: None,
        }
    }

    /// Open the calendar card on the month containing `today`.
    pub fn calendar(now: chrono::NaiveDateTime) -> Self {
        Self::Calendar {
            view: crate::jwm::features::CalendarView::new(now.date()),
            overview: None,
            preferred_day: chrono::Datelike::day(&now),
            anchor: None,
            copied: None,
            clock: crate::jwm::features::calendar::clock_line(&now),
        }
    }

    pub fn is_calendar(&self) -> bool {
        matches!(self, Self::Calendar { .. })
    }

    pub fn is_keybindings(&self) -> bool {
        matches!(self, Self::Info { .. })
    }

    /// The calendar card's view while the card is the panel on screen. The
    /// pointer's click mapper reads it; the keys mutate it through
    /// [`Self::shift_calendar`].
    #[must_use]
    pub fn calendar_view(&self) -> Option<crate::jwm::features::CalendarView> {
        match self {
            Self::Calendar { view, .. } => Some(*view),
            _ => None,
        }
    }

    pub(crate) fn calendar_overview(&self) -> Option<super::calendar::YearOverview> {
        match self {
            Self::Calendar { overview, .. } => *overview,
            _ => None,
        }
    }

    pub(crate) fn close_calendar_overview(&mut self, accept: bool) -> bool {
        let Self::Calendar {
            view,
            preferred_day,
            overview,
            copied,
            ..
        } = self
        else {
            return false;
        };
        let Some(draft) = overview.take() else {
            return false;
        };
        if accept && (draft.cursor != *view || draft.preferred_day != *preferred_day) {
            *view = draft.cursor;
            *preferred_day = draft.preferred_day;
            *copied = None;
        }
        true
    }

    pub(crate) fn calendar_grid(
        &mut self,
        viewport: [f32; 2],
        size: f32,
    ) -> Option<crate::backend::api::CalendarGrid> {
        let selected = self.selected_date()?;
        let Self::Calendar {
            view,
            overview,
            anchor,
            copied,
            ..
        } = self
        else {
            return None;
        };
        let Some(grid) = crate::backend::api::CalendarGrid::new(
            viewport, size, view.today, selected, *anchor, *copied,
        ) else {
            // Do not leave invisible draft input active on a text-only output.
            *overview = None;
            return None;
        };
        if let Some(draft) = overview {
            let date = draft.cursor.date(draft.preferred_day)?;
            let grid = grid.show_year(viewport, size, date);
            draft.columns = grid.year?.columns as i32;
            return Some(grid);
        }
        Some(grid)
    }

    pub(crate) fn selected_date(&self) -> Option<chrono::NaiveDate> {
        let Self::Calendar {
            view,
            preferred_day,
            ..
        } = self
        else {
            return None;
        };
        view.date(*preferred_day)
    }

    pub(crate) fn calendar_anchor(&self) -> Option<chrono::NaiveDate> {
        match self {
            Self::Calendar { anchor, .. } => *anchor,
            _ => None,
        }
    }

    pub(crate) fn select_date(&mut self, date: chrono::NaiveDate) {
        use chrono::Datelike;
        if let Self::Calendar {
            view,
            preferred_day,
            copied,
            ..
        } = self
        {
            view.year = date.year();
            view.month = date.month();
            *preferred_day = date.day();
            *copied = None;
        }
    }

    /// Step the shown month, year, or jump back to today.
    pub fn shift_calendar(&mut self, months: i32, years: i32, to_today: bool) {
        if let Self::Calendar {
            view,
            preferred_day,
            copied,
            ..
        } = self
        {
            *copied = None;
            if to_today {
                view.reset();
                *preferred_day = chrono::Datelike::day(&view.today);
                return;
            }
            if months != 0 {
                view.shift_month(months);
            }
            if years != 0 {
                view.shift_year(years);
            }
        }
    }

    // -----------------------------------------------------------------
    // List panels
    //
    // Four panels share one representation; these keep the callers' names,
    // so each still reads as "the Wi-Fi picker" or "the notification
    // center" without four copies of the same state machine underneath.
    // -----------------------------------------------------------------

    fn list_panel(&self) -> Option<(ListKind, &[ListRow], usize)> {
        let Self::ListPanel {
            kind,
            rows,
            selected,
            ..
        } = self
        else {
            return None;
        };
        Some((*kind, rows.as_slice(), *selected))
    }

    fn is_list(&self, wanted: ListKind) -> bool {
        matches!(self, Self::ListPanel { kind, .. } if *kind == wanted)
    }

    fn selected_row(&self, wanted: ListKind) -> Option<&ListRow> {
        let (kind, rows, selected) = self.list_panel()?;
        (kind == wanted).then(|| rows.get(selected)).flatten()
    }

    fn selected_notification_row(&self) -> Option<&ListRow> {
        let (kind, rows, selected) = self.list_panel()?;
        kind.notifications().then(|| rows.get(selected)).flatten()
    }

    fn selected_notification_row_mut(&mut self) -> Option<&mut ListRow> {
        let Self::ListPanel {
            kind,
            rows,
            selected,
            ..
        } = self
        else {
            return None;
        };
        if !kind.notifications() {
            return None;
        }
        rows.get_mut(*selected)
    }

    /// Replace a panel's rows, holding the selection on the same key when it
    /// survived the refresh.
    fn set_rows(&mut self, wanted: ListKind, next: Vec<ListRow>) {
        let viewport = self.list_viewport_anchor();
        let Self::ListPanel {
            kind,
            rows,
            selected,
            message,
            ..
        } = self
        else {
            return;
        };
        if *kind != wanted {
            return;
        }
        let previous = rows.get(*selected).map(|row| row.key.clone());
        *rows = next;
        *selected = previous
            .and_then(|key| rows.iter().position(|row| row.key == key))
            .unwrap_or(0);
        message.clear();
        self.restore_list_viewport_anchor(viewport);
    }

    fn set_list_message(&mut self, wanted: ListKind, text: impl Into<String>) {
        if let Self::ListPanel { kind, message, .. } = self
            && *kind == wanted
        {
            *message = text.into();
        }
    }

    fn open_list(kind: ListKind, message: impl Into<String>, empty: impl Into<String>) -> Self {
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind,
            rows: Vec::new(),
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 0,
            message: message.into(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: empty.into(),
        }
    }

    // --- Notification center ---

    /// Build the notification center from the live history, newest first.
    /// Each row's icon is the sender's app name resolved through the same
    /// cached lookup the switcher's window rows use; a miss — the common
    /// case, see [`notification_row_icon`] — leaves the row text-only,
    /// exactly as it was.
    pub fn notification_center(
        center: &crate::jwm::features::NotificationCenter,
        now_unix_ms: u64,
    ) -> Self {
        Self::notification_rows(center, now_unix_ms, None)
    }

    fn notification_rows(
        center: &crate::jwm::features::NotificationCenter,
        now_unix_ms: u64,
        search: Option<String>,
    ) -> Self {
        Self::build_notices(
            center,
            now_unix_ms,
            search,
            NoticeView::default(),
            None,
            None,
        )
    }

    fn build_notices(
        center: &super::NotificationCenter,
        now_unix_ms: u64,
        search: Option<String>,
        mut view: NoticeView,
        keep: Option<u32>,
        notice_scope: Option<Arc<NoticeScope>>,
    ) -> Self {
        let searching = search.is_some();
        let records = view.records(center, searching, keep);
        let query = search.unwrap_or_default();
        let normalized = lowercase_key(&query);
        let filter = super::notifications::NotificationSearch::parse(&normalized, now_unix_ms);
        view.age_snapshot_ms = filter.as_ref().and_then(|f| f.age_snapshot_ms());
        let kind = if searching {
            ListKind::NotificationSearch(view)
        } else {
            ListKind::Notifications(view)
        };
        let mut row_icons: Vec<Option<String>> = Vec::new();
        let rows = records
            .into_iter()
            .filter(|record| {
                notice_scope
                    .as_ref()
                    .is_none_or(|scope| scope.app == record.app)
            })
            .filter_map(|record| {
                let actions = filter.as_ref()?.visible_actions(record)?;
                Some((record, actions))
            })
            .map(|(record, actions)| {
                row_icons.push(notification_row_icon(&record.app));
                let sender = center.sender_mute(record, now_unix_ms);
                ListRow {
                    key: record.id.to_string(),
                    text: super::notifications::panel_row_plain(
                        record,
                        now_unix_ms,
                        sender.as_ref(),
                    ),
                    data: RowData::Notification {
                        id: record.id,
                        sender,
                        cursor: super::notifications::default_action_index(&actions),
                        actions,
                    },
                }
            })
            .collect();
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind,
            rows,
            row_icons,
            source_rows: None,
            notice_scope,
            clipboard_selection: None,
            selected: 0,
            message: String::new(),
            prompt: None,
            query,
            query_history: Default::default(),
            empty: "No notifications".to_string(),
        }
    }

    pub fn is_notification_center(&self) -> bool {
        matches!(self, Self::ListPanel { kind, .. } if kind.notifications())
    }

    pub(crate) fn searching_notifications(&self) -> bool {
        matches!(
            self,
            Self::ListPanel {
                kind: ListKind::NotificationSearch(_),
                ..
            }
        )
    }

    /// Search is explicit so single-key actions still work in normal mode.
    /// Only the live history can supply rows, including when the filter widens.
    pub(crate) fn edit_notification_query(
        &mut self,
        center: &crate::jwm::features::NotificationCenter,
        edit: NotificationEdit,
    ) {
        if matches!(edit, NotificationEdit::Cancel) && self.leave_notice_scope(center) {
            return;
        }
        let Self::ListPanel {
            kind,
            query,
            query_history,
            ..
        } = self
        else {
            return;
        };
        match edit {
            NotificationEdit::Search(initial) if matches!(kind, ListKind::Notifications(_)) => {
                *kind = ListKind::NotificationSearch(kind.notices().unwrap());
                query.clear();
                query.push_str(initial);
                *query_history = Default::default();
            }
            _ if !matches!(kind, ListKind::NotificationSearch(_)) => return,
            NotificationEdit::Cancel => {
                *kind = ListKind::Notifications(kind.notices().unwrap());
                *query_history = Default::default();
                query.clear();
            }
            NotificationEdit::Type(ch) => {
                if !query_history.push(query, ch) {
                    return;
                }
            }
            NotificationEdit::Backspace => {
                if !query_history.backspace(query) {
                    return;
                }
            }
            NotificationEdit::DeleteWord => {
                if !query_history.delete_word(query) {
                    return;
                }
            }
            NotificationEdit::Clear => {
                if !query_history.clear(query) {
                    return;
                }
            }
            NotificationEdit::Search(_) => return,
        }
        self.resume_keyboard_viewport();
        self.rebuild_notification_rows(center, super::notifications::now_unix_ms(), false);
    }

    pub fn refresh_notification_center(
        &mut self,
        center: &crate::jwm::features::NotificationCenter,
        now_unix_ms: u64,
    ) {
        self.rebuild_notification_rows(center, now_unix_ms, true);
    }

    fn rebuild_notification_rows(
        &mut self,
        center: &crate::jwm::features::NotificationCenter,
        now_unix_ms: u64,
        refreshing: bool,
    ) {
        if !self.is_notification_center() {
            return;
        }
        let viewport = self.list_viewport_anchor();
        let mut view = self.notice_view().unwrap();
        view.confirm = None;
        // Editing a filter may hide the expanded sender without changing
        // its identity. Only a history update can invalidate that sender.
        if refreshing && let Some(id) = view.expanded {
            let same_sender = self.list_panel().is_some_and(|(_, rows, _)| {
                rows.iter().any(|r| {
                    matches!(&r.data,RowData::Notification{id:old,sender:Some(sender),..}
                    if *old==id && center.get(id).is_some_and(|n|n.app==sender.sender_name()))
                })
            });
            if !same_sender {
                view.expanded = None;
            }
        }
        let keep = self.selected_notification_cursor().map(|(id, _)| id);
        let mut next = Self::build_notices(
            center,
            now_unix_ms,
            self.search_query().map(str::to_owned),
            view,
            keep,
            self.notice_scope().cloned(),
        );
        // A replacement can move the selected message out of a search.
        // Keep Enter and Delete inactive through later arrivals until the
        // user picks another result or edits the filter.
        if refreshing
            && let Some((_, rows, old)) = self.list_panel()
            && (self.searching_notifications() || self.notifications_grouped() || old >= rows.len())
            && (!rows.is_empty() || old != 0)
            && let Self::ListPanel { rows, selected, .. } = &mut next
        {
            *selected = rows.len().max(1);
        }
        if let Some(ListRow {
            data:
                RowData::Notification {
                    id,
                    actions,
                    cursor,
                    ..
                },
            ..
        }) = self.selected_notification_row()
        {
            next.restore_visible_action(*id, actions, *cursor);
        }
        if let (
            Self::ListPanel { query_history, .. },
            Self::ListPanel {
                query_history: destination,
                ..
            },
        ) = (&mut *self, &mut next)
        {
            *destination = std::mem::take(query_history);
        }
        next.restore_list_viewport_anchor(viewport);
        *self = next;
    }

    pub(crate) fn toggle_notification_sender(
        &mut self,
        center: &mut super::notifications::NotificationCenter,
        now_ms: u64,
    ) {
        if !matches!(
            self,
            Self::ListPanel {
                kind: ListKind::Notifications(_),
                ..
            }
        ) {
            return;
        }
        let Some(ListRow {
            data:
                RowData::Notification {
                    id,
                    sender: Some(sender),
                    ..
                },
            ..
        }) = self.selected_notification_row()
        else {
            return;
        };
        let result = center.toggle_sender_mute(*id, sender, now_ms);
        self.refresh_notification_center(center, now_ms);
        if let Err(message) = result
            && let Self::ListPanel {
                message: status, ..
            } = self
        {
            *status = message.into();
        }
    }

    /// The selected notification: its identifier and the action under its
    /// cursor, if it offered any.
    pub fn selected_notification(&self) -> Option<(u32, Option<String>)> {
        match &self.selected_notification_row()?.data {
            RowData::Notification {
                id,
                actions,
                cursor,
                ..
            } => Some((*id, actions.get(*cursor).map(|action| action.key.clone()))),
            _ => None,
        }
    }

    /// Step the selected row's action cursor, wrapping. Does nothing on a row
    /// with fewer than two actions — there is nowhere to move.
    pub fn move_notification_action(&mut self, delta: isize) {
        let Some(row) = self.selected_notification_row_mut() else {
            return;
        };
        let RowData::Notification {
            actions, cursor, ..
        } = &mut row.data
        else {
            return;
        };
        if actions.len() < 2 {
            return;
        }
        let count = actions.len() as isize;
        *cursor = (*cursor as isize + delta).rem_euclid(count) as usize;
    }

    /// Point the selected row's action cursor at `index`, as hovering the
    /// chip does — the pointer counterpart of Left/Right, under the same
    /// guard: a row with fewer than two actions has nowhere to move. Returns
    /// whether the cursor moved; when it did, the strip redraws to show the
    /// mark's new home.
    pub fn hover_notification_action(&mut self, index: usize) -> bool {
        let Some(row) = self.selected_notification_row_mut() else {
            return false;
        };
        let RowData::Notification {
            actions, cursor, ..
        } = &mut row.data
        else {
            return false;
        };
        if actions.len() < 2 || index >= actions.len() || *cursor == index {
            return false;
        }
        *cursor = index;
        true
    }

    /// The action a digit key names on the selected row, if the row offers
    /// that many. A digit beyond the offered count names nothing.
    pub fn notification_action_at(&self, index: usize) -> Option<(u32, String)> {
        match &self.selected_notification_row()?.data {
            RowData::Notification { id, actions, .. } => {
                Some((*id, actions.get(index)?.key.clone()))
            }
            _ => None,
        }
    }

    /// Which notification is selected and where its action cursor sits, so a
    /// rebuild can put the user back where they were.
    pub fn selected_notification_cursor(&self) -> Option<(u32, usize)> {
        match &self.selected_notification_row()?.data {
            RowData::Notification { id, cursor, .. } => Some((*id, *cursor)),
            _ => None,
        }
    }

    /// Select the row for `id` again and put its cursor back. Silently does
    /// nothing when that notification is gone — it was closed while the panel
    /// was being rebuilt, and the fresh selection is the right answer then.
    pub fn restore_notification_cursor(&mut self, id: u32, cursor: usize) {
        self.select_notification_action(id, |_| cursor);
    }

    // Search can hide the original default button or change the slot of a
    // surviving key. Resolve against the new, visible buttons on every edit,
    // history refresh and transition into or out of a sender.
    fn restore_visible_action(
        &mut self,
        id: u32,
        previous: &[super::notifications::NotificationAction],
        cursor: usize,
    ) {
        self.select_notification_action(id, |visible| {
            super::notifications::refreshed_action_index(previous, cursor, visible)
        });
    }

    fn select_notification_action(
        &mut self,
        id: u32,
        resolve: impl FnOnce(&[super::notifications::NotificationAction]) -> usize,
    ) {
        let Self::ListPanel {
            kind,
            rows,
            selected,
            ..
        } = self
        else {
            return;
        };
        if !kind.notifications() {
            return;
        }
        let Some(index) = rows.iter().position(
            |row| matches!(&row.data, RowData::Notification { id: other, .. } if *other == id),
        ) else {
            return;
        };
        *selected = index;
        if let RowData::Notification {
            actions,
            cursor: at,
            ..
        } = &mut rows[index].data
        {
            let cursor = resolve(actions);
            if cursor < actions.len() {
                *at = cursor;
            }
        }
    }

    /// The strip drawn under the selected row, when it has buttons to show.
    fn selected_action_strip(&self) -> Option<String> {
        if self.notice_view().is_some_and(|v| v.capacity.is_some()) {
            return None;
        }
        match &self.selected_notification_row()?.data {
            RowData::Notification {
                actions, cursor, ..
            } if !actions.is_empty() => Some(crate::jwm::features::notifications::action_strip(
                actions, *cursor,
            )),
            _ => None,
        }
    }

    /// Drop one row after its notification was dismissed. The highlight stays
    /// on the notification it was on: removing a row above the selection (an
    /// app withdrawing a newer notification over IPC) shifts the index down
    /// with it, so Return never lands on a row the user did not pick. Only
    /// when the selected row itself goes does the row that slid into its
    /// place take the highlight.
    pub fn remove_notification(&mut self, id: u32) {
        self.cancel_notice_clear();
        let viewport = self.list_viewport_anchor();
        let Self::ListPanel {
            kind,
            rows,
            row_icons,
            selected,
            ..
        } = self
        else {
            return;
        };
        if !kind.notifications() {
            return;
        }
        let Some(index) = rows.iter().position(
            |row| matches!(&row.data, RowData::Notification { id: other, .. } if *other == id),
        ) else {
            return;
        };
        let inactive = *selected >= rows.len();
        rows.remove(index);
        // The icons ride beside the rows; dropping one without the other
        // would misalign every row below it.
        if index < row_icons.len() {
            row_icons.remove(index);
        }
        // Rows below the removed one moved up a slot; follow the selected
        // one instead of letting the next-older notification inherit it.
        if index < *selected {
            *selected -= 1;
        }
        *selected = if inactive {
            rows.len().max(1)
        } else {
            (*selected).min(rows.len().saturating_sub(1))
        };
        self.restore_list_viewport_anchor(viewport);
    }

    /// Empty the open notification center after a clear-all.
    pub fn clear_notifications(&mut self) {
        self.cancel_notice_clear();
        if let Self::ListPanel {
            kind,
            rows,
            row_icons,
            selected,
            list_scroll,
            ..
        } = self
            && kind.notifications()
        {
            rows.clear();
            row_icons.clear();
            *selected = 0;
            *list_scroll = None;
        }
    }

    // --- Clipboard picker ---

    /// Keep each thumbnail key aligned with its filtered row. Only visible
    /// rows will publish their image bytes to the compositor.
    fn clipboard_rows(
        history: &super::ClipboardHistory,
        filter: ClipboardQuery,
        marks: Option<&super::clipboard::ClipboardSelection>,
    ) -> (Vec<ListRow>, Vec<Option<String>>) {
        let mut rows = Vec::new();
        let mut row_icons = Vec::new();
        for (index, id, row) in history.filtered_rows(filter, marks) {
            row_icons.push(row.icon);
            rows.push(ListRow {
                key: id.to_string(),
                text: row.text,
                data: RowData::Clipboard {
                    index,
                    detail_start: row.detail_start,
                    details: row.details,
                },
            });
        }
        (rows, row_icons)
    }

    /// Rebuild the open clipboard picker's rows and icons from `history`,
    /// keeping the selected copy across new arrivals, pinning and recopying.
    fn rebuild_clipboard_rows(
        &mut self,
        history: &crate::jwm::features::ClipboardHistory,
        reason: ClipboardRefresh,
    ) {
        let Some(query) = self.clipboard_query() else {
            return;
        };
        // Changing marks normally only changes the order badges. Avoid
        // rescanning copies unless the query actually tests membership.
        if reason == ClipboardRefresh::Marks && !query.contains([':', '：']) {
            return;
        }
        // A mark toggle changes membership within the existing age snapshot.
        let snapshot = self
            .clipboard_age_snapshot()
            .filter(|_| reason == ClipboardRefresh::Marks);
        let filter = ClipboardQuery::parse_at(query, snapshot);
        if reason == ClipboardRefresh::Marks && !filter.uses_marks() {
            return;
        }
        let viewport = self.list_viewport_anchor();
        let Self::ListPanel {
            rows,
            row_icons,
            selected,
            message,
            clipboard_selection,
            prompt,
            ..
        } = self
        else {
            return;
        };
        if let Some(selection) = clipboard_selection {
            selection.age_snapshot_ms = filter.age_snapshot_ms;
        }
        let previous = rows.get(*selected).map(|row| row.key.clone());
        // A pin or mark change can hide the highlighted copy.
        // Never redirect Enter, Delete or Ctrl+P to its former neighbour.
        // Keep the inactive state across an empty list and later arrivals.
        let keep_target = match reason {
            ClipboardRefresh::Edit => false,
            ClipboardRefresh::History => previous.is_some() || *selected != 0,
            // Resetting marks can bring rows back into an empty view.
            // Leave it for the user to choose one before acting on it.
            ClipboardRefresh::Marks => true,
        };
        // If the final mark was evicted while browsing another row, Enter
        // must not silently switch to offering that unrelated single copy.
        let remaining = clipboard_selection
            .as_mut()
            .filter(|_| reason == ClipboardRefresh::History)
            .and_then(|selection| {
                let before = selection.len();
                selection.refresh(history);
                (selection.len() < before).then_some(selection.len())
            });
        let (next_rows, next_icons) =
            Self::clipboard_rows(history, filter, clipboard_selection.as_deref());
        *rows = next_rows;
        *row_icons = next_icons;
        *selected = previous
            .and_then(|key| rows.iter().position(|row| row.key == key))
            .unwrap_or(if keep_target { rows.len().max(1) } else { 0 });
        message.clear();
        if let Some(count) = remaining {
            if count == 0 {
                *selected = rows.len().max(1);
                message.push_str("Marked copies are no longer available");
            } else {
                *message = format!("Selection changed · {count} remaining");
            }
        }
        // A changed history must not be deleted using a confirmation shown
        // for an older set of entries, even if its count happened to match.
        *prompt = None;
        self.restore_list_viewport_anchor(viewport);
    }

    /// Build the clipboard picker with pins first, newest in each group. The
    /// filter starts empty on every open, like the launcher's query.
    pub fn clipboard_picker(history: &crate::jwm::features::ClipboardHistory) -> Self {
        let (rows, row_icons) = Self::clipboard_rows(history, ClipboardQuery::parse(""), None);
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Clipboard,
            rows,
            row_icons,
            source_rows: None,
            notice_scope: None,
            clipboard_selection: Some(Box::default()),
            selected: 0,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "Clipboard history is empty".to_string(),
        }
    }

    pub fn is_clipboard_picker(&self) -> bool {
        self.is_list(ListKind::Clipboard)
    }

    /// Count the entire live history, including filtered-out copies.
    pub fn request_clipboard_clear(
        &mut self,
        history: &crate::jwm::features::ClipboardHistory,
        scope: ClipboardClearScope,
    ) -> bool {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            prompt,
            message,
            ..
        } = self
        else {
            return false;
        };
        if history.is_empty() || prompt.is_some() {
            return false;
        }
        let count = history.len();
        let pinned = history.pinned_count();
        if scope == ClipboardClearScope::Unpinned {
            // Never turn the preserve-pins shortcut into a full clear.
            if pinned == 0 {
                *message = "No pins to keep. Ctrl+Del clears all history.".into();
                return false;
            }
            if pinned == count {
                *message = "All copies are pinned.".into();
                return false;
            }
        }
        message.clear();
        *prompt = Some(PromptKind::ClearClipboard {
            count,
            pinned,
            scope,
        });
        true
    }

    pub fn clipboard_clear_pending(&self) -> bool {
        self.clipboard_clear_scope().is_some()
    }

    pub(crate) fn clipboard_clear_scope(&self) -> Option<ClipboardClearScope> {
        match self {
            Self::ListPanel {
                kind: ListKind::Clipboard,
                prompt: Some(PromptKind::ClearClipboard { scope, .. }),
                ..
            } => Some(*scope),
            _ => None,
        }
    }

    /// Return to the same query and selection without losing any history.
    pub fn cancel_clipboard_clear(&mut self) -> bool {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            prompt,
            row_limit,
            ..
        } = self
        else {
            return false;
        };
        if !matches!(prompt, Some(PromptKind::ClearClipboard { .. })) {
            return false;
        }
        *prompt = None;
        // A zero-row viewport is exclusive to a compact confirmation.
        // The next layout pass will restore the regular page capacity.
        if *row_limit == Some(0) {
            *row_limit = None;
        }
        true
    }

    /// Position in the history of the selected entry.
    pub fn selected_clipboard(&self) -> Option<usize> {
        match self.selected_row(ListKind::Clipboard)?.data {
            RowData::Clipboard { index, .. } => Some(index),
            _ => None,
        }
    }

    pub(in crate::jwm) fn clipboard_target(&self) -> Option<(u64, usize)> {
        if self.clipboard_clear_pending() {
            return None;
        }
        let row = self.selected_row(ListKind::Clipboard)?;
        let RowData::Clipboard { detail_start, .. } = row.data else {
            return None;
        };
        Some((row.key.parse().ok()?, detail_start))
    }

    pub(crate) fn clipboard_detail(
        &self,
        history: &crate::jwm::features::ClipboardHistory,
    ) -> Option<crate::backend::api::PickerDetail> {
        if let Some(selection) = self.clipboard_marks() {
            return selection.detail(history, self.clipboard_target().map(|(id, _)| id));
        }
        let (id, start) = self.clipboard_target()?;
        history.detail(id, start)
    }

    pub(crate) fn clipboard_marks(&self) -> Option<&super::clipboard::ClipboardSelection> {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            clipboard_selection: Some(selection),
            prompt: None,
            ..
        } = self
        else {
            return None;
        };
        (selection.len() > 0).then_some(selection)
    }

    pub(crate) fn cancel_clipboard_marks(&mut self, history: &super::ClipboardHistory) -> bool {
        if let Self::ListPanel {
            clipboard_selection: Some(selection),
            prompt: None,
            message,
            ..
        } = self
            && selection.len() > 0
        {
            selection.clear();
            message.clear();
            self.rebuild_clipboard_rows(history, ClipboardRefresh::Marks);
            return true;
        }
        false
    }

    pub(crate) fn set_clipboard_separator(
        &mut self,
        expected: u64,
        separator: crate::backend::api::ClipboardSeparator,
        history: &super::ClipboardHistory,
    ) {
        if let Self::ListPanel {
            clipboard_selection: Some(selection),
            message,
            prompt: None,
            ..
        } = self
            && selection.len() > 0
            && selection.revision() == expected
        {
            message.clear();
            if let Err(reason) = selection.set_separator(separator, history) {
                message.push_str(reason);
            }
        }
    }

    pub(crate) fn move_clipboard_mark(
        &mut self,
        expected: u64,
        id: u64,
        direction: crate::backend::api::MoveDirection,
        to_edge: bool,
    ) -> bool {
        // Focus can move without changing the mark revision. Require both
        // the painted revision and the same highlighted history entry.
        if self
            .clipboard_target()
            .is_some_and(|(current, _)| current == id)
            && let Self::ListPanel {
                clipboard_selection: Some(selection),
                message,
                ..
            } = self
            && selection.revision() == expected
            && selection.move_mark(id, direction, to_edge)
        {
            message.clear();
            return true;
        }
        false
    }

    pub(crate) fn reverse_clipboard_marks(&mut self) {
        if let Self::ListPanel {
            kind: ListKind::Clipboard,
            clipboard_selection: Some(selection),
            message,
            prompt: None,
            ..
        } = self
            && selection.reverse()
        {
            message.clear();
        }
    }

    pub(crate) fn toggle_clipboard_mark(&mut self, history: &super::ClipboardHistory) {
        if let Some((id, _)) = self.clipboard_target()
            && let Self::ListPanel {
                clipboard_selection: Some(selection),
                message,
                ..
            } = self
        {
            message.clear();
            if let Err(reason) = selection.toggle(id, history) {
                message.push_str(reason);
            } else {
                self.rebuild_clipboard_rows(history, ClipboardRefresh::Marks);
            }
        }
    }

    pub(crate) fn has_filtered_clipboard_text(&self, history: &super::ClipboardHistory) -> bool {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            rows,
            prompt: None,
            ..
        } = self
        else {
            return false;
        };
        rows.iter().any(|row| {
            matches!(row.data, RowData::Clipboard { index, .. }
                if matches!(history.get(index), Some(super::ClipboardEntry::Text { .. })))
        })
    }

    pub(crate) fn mark_filtered_clipboard_text(&mut self, history: &super::ClipboardHistory) {
        if let Self::ListPanel {
            kind: ListKind::Clipboard,
            rows,
            clipboard_selection: Some(selection),
            prompt: None,
            message,
            ..
        } = self
        {
            // Use the complete filtered list, including off-screen results.
            let ids = rows.iter().map(|row| row.key.parse().ok());
            message.clear();
            let before = selection.len();
            if let Err(reason) = selection.mark_all_text(ids, history) {
                message.push_str(reason);
            } else if selection.len() != before {
                self.rebuild_clipboard_rows(history, ClipboardRefresh::Marks);
            }
        }
    }

    /// Prefix the visible slice after icon fallback, so a missing icon font
    /// never removes an order number or exposes a private-use glyph.
    pub(crate) fn number_clipboard_marks(&self, items: &mut [String]) {
        let Some(selection) = self.clipboard_marks() else {
            return;
        };
        let Self::ListPanel { rows, .. } = self else {
            return;
        };
        let slice = self.rendered_panel_slice();
        for (row, item) in rows
            .iter()
            .skip(slice.first)
            .take(slice.rendered)
            .zip(items)
        {
            if let Ok(id) = row.key.parse()
                && let Some(n) = selection.number(id)
            {
                item.insert_str(0, &format!("#{n}  "));
            }
        }
    }

    /// Publish only the visible images. The side band discards payloads as
    /// they scroll out, so a newly visible row may need its bytes again.
    pub(crate) fn register_clipboard_icons(
        &self,
        history: &crate::jwm::features::ClipboardHistory,
        icons: &[Option<String>],
    ) {
        use crate::backend::compositor_common::row_icons::register_memory_icon_bytes;
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            rows,
            ..
        } = self
        else {
            return;
        };
        let slice = self.rendered_panel_slice();
        for (row, key) in rows[slice.first..].iter().zip(icons) {
            if let Some(key) = key
                && let Ok(id) = row.key.parse()
                && let Some(crate::jwm::features::ClipboardEntry::Png { bytes, .. }) =
                    history.entry_by_id(id)
            {
                register_memory_icon_bytes(key.clone(), bytes);
            }
        }
    }

    /// One trailing label per rendered copy, including a fractional scroll's
    /// guard row. Prompts, messages and empty-state lines have no metadata.
    #[must_use]
    pub(crate) fn clipboard_details(&self) -> Vec<String> {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            rows,
            ..
        } = self
        else {
            return Vec::new();
        };
        let slice = self.rendered_panel_slice();
        rows[slice.first..slice.first + slice.rendered]
            .iter()
            .map(|row| match &row.data {
                RowData::Clipboard { details, .. } => details.clone(),
                _ => String::new(),
            })
            .collect()
    }

    /// The open clipboard picker's filter query.
    pub fn clipboard_query(&self) -> Option<&str> {
        let Self::ListPanel { kind, query, .. } = self else {
            return None;
        };
        (*kind == ListKind::Clipboard).then_some(query.as_str())
    }

    pub(super) fn clipboard_age_snapshot(&self) -> Option<u64> {
        let Self::ListPanel {
            clipboard_selection: Some(selection),
            ..
        } = self
        else {
            return None;
        };
        selection.age_snapshot_ms
    }

    pub(crate) fn clipboard_scope(&self) -> Option<ClipboardScope> {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            prompt: None,
            query,
            ..
        } = self
        else {
            return None;
        };
        ClipboardQuery::scope(query).map(|(scope, _)| scope)
    }

    pub(crate) fn set_clipboard_filter(
        &mut self,
        history: &crate::jwm::features::ClipboardHistory,
        select: impl FnOnce(ClipboardScope) -> ClipboardScope,
    ) -> bool {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            prompt: None,
            query,
            query_history,
            message,
            ..
        } = self
        else {
            return false;
        };
        match ClipboardQuery::with_scope(query, select) {
            Ok(next) if *query == next => return false,
            Ok(next) if next.chars().count() <= MAX_SHELL_QUERY_CHARS => {
                query_history.replace(query, next)
            }
            Ok(_) => {
                *message = "Shorten the search to switch filters.".into();
                return false;
            }
            Err(reason) => {
                *message = reason.into();
                return false;
            }
        }
        self.resume_keyboard_viewport();
        self.rebuild_clipboard_rows(history, ClipboardRefresh::Edit);
        true
    }

    /// Refilter live copies just once per successful edit. In particular,
    /// holding Backspace on an empty field cannot churn rows or arm a target.
    fn edit_clipboard_query(
        &mut self,
        history: &crate::jwm::features::ClipboardHistory,
        edit: impl FnOnce(&mut QueryHistory, &mut String) -> bool,
    ) {
        if self.is_clipboard_picker()
            && let Some((query, edits)) = self.query_editor()
            && edit(edits, query)
        {
            self.resume_keyboard_viewport();
            self.rebuild_clipboard_rows(history, ClipboardRefresh::Edit);
        }
    }

    pub fn push_clipboard_query(
        &mut self,
        ch: char,
        history: &crate::jwm::features::ClipboardHistory,
    ) {
        self.edit_clipboard_query(history, |edits, query| edits.push(query, ch));
    }

    pub fn pop_clipboard_query(&mut self, history: &crate::jwm::features::ClipboardHistory) {
        self.edit_clipboard_query(history, QueryHistory::backspace);
    }

    pub fn clear_clipboard_query(&mut self, history: &crate::jwm::features::ClipboardHistory) {
        self.edit_clipboard_query(history, QueryHistory::clear);
    }

    /// Empty search fields still consume editing shortcuts. Confirmation
    /// prompts and secret fields own their input separately.
    pub(crate) fn search_query(&self) -> Option<&str> {
        match self {
            Self::ControlCenter {
                search: Some(search),
                ..
            } => Some(&search.query),
            Self::Launcher { query, .. }
            | Self::Info { query, .. }
            | Self::ListPanel {
                kind:
                    ListKind::Appearance { .. }
                    | ListKind::NotificationSearch(_)
                    | ListKind::Clipboard
                    | ListKind::Wallpaper { .. }
                    | ListKind::Music
                    | ListKind::Video,
                query,
                prompt: None,
                ..
            } => Some(query),
            _ => None,
        }
    }

    pub(crate) fn search_prompt(&self) -> Option<&'static str> {
        if self.shell_hub_uses_output_scale() {
            return Some(if self.searching_hub() {
                "Find a control or shortcut"
            } else {
                "Find a control or shortcut   (Ctrl+F)"
            });
        }
        self.search_query()?;
        Some(match self {
            Self::ListPanel {
                kind: ListKind::Appearance { .. },
                ..
            } => "Search appearance settings",
            Self::Launcher {
                restore_targets: Some(_),
                ..
            } => "Find a minimized window",
            Self::Launcher { .. } => "Search apps, windows and settings",
            Self::ListPanel {
                kind: ListKind::Clipboard,
                ..
            } if self.clipboard_marks().is_some() => "Review copies · is:marked · is:unmarked",
            Self::ListPanel {
                kind: ListKind::Clipboard,
                ..
            } => "Search clipboard · type:link text:api · pos:<=5 lines:1 · age:<15m",
            Self::ListPanel {
                kind: ListKind::NotificationSearch(_),
                ..
            } if self.notice_scope().is_some() => "Search this app · title:  body:  has:actions",
            Self::ListPanel {
                kind: ListKind::NotificationSearch(_),
                ..
            } => "Search notifications · app:  title:  body:  is:critical",
            Self::ListPanel {
                kind: ListKind::Wallpaper { scope, .. },
                ..
            } => scope.prompt(),
            Self::ListPanel {
                kind: ListKind::Music,
                ..
            } => "Search music",
            Self::ListPanel {
                kind: ListKind::Video,
                ..
            } => "Search videos",
            Self::Info {
                scope: Some(crate::backend::api::ShortcutScope::Gestures),
                ..
            } => "Find a gesture or try swipe left",
            Self::Info {
                scope: Some(crate::backend::api::ShortcutScope::All),
                ..
            } => "Find a shortcut or try Alt+R",
            Self::Info { .. } => "Search this group",
            _ => "Type to filter",
        })
    }

    /// Whether a click in the search field can select text for replacement.
    #[must_use]
    pub fn has_search_query(&self) -> bool {
        self.search_query().is_some_and(|query| !query.is_empty())
    }

    /// Delete the last whitespace-delimited word and any trailing spaces.
    /// Refilter just once, even when the word contains many Unicode scalars.
    pub(crate) fn delete_search_word(&mut self, history: &crate::jwm::features::ClipboardHistory) {
        if !self.has_search_query() || self.searching_notifications() {
            return;
        }
        let Some((query, edits)) = self.query_editor() else {
            return;
        };
        if !edits.delete_word(query) {
            return;
        }
        if self.is_clipboard_picker() {
            self.resume_keyboard_viewport();
            self.rebuild_clipboard_rows(history, ClipboardRefresh::Edit);
        } else {
            self.refresh_search_after_edit();
        }
    }

    /// Clipboard and notification searches need their live sources to refresh.
    pub fn clear_search_query(&mut self) {
        if self.is_clipboard_picker() || self.searching_notifications() {
            return;
        }
        if let Some((query, edits)) = self.query_editor()
            && edits.clear(query)
        {
            self.refresh_search_after_edit();
        }
    }

    /// Rebuild the open clipboard picker after the history changed,
    /// reapplying the filter the user has typed.
    ///
    /// A copy keeps its session-local key even if its history index changes.
    pub fn refresh_clipboard(&mut self, history: &crate::jwm::features::ClipboardHistory) {
        if !self.is_clipboard_picker() {
            return;
        }
        self.rebuild_clipboard_rows(history, ClipboardRefresh::History);
    }

    /// Replace the clipboard picker's status line.
    pub fn set_clipboard_message(&mut self, text: impl Into<String>) {
        self.set_list_message(ListKind::Clipboard, text);
    }

    // --- Wi-Fi picker ---

    /// Open the Wi-Fi picker in its scanning state. The list arrives later:
    /// nmcli's first scan takes seconds and must not block the compositor.
    pub fn wifi_picker(message: impl Into<String>) -> Self {
        Self::open_list(ListKind::Wifi, message, "No networks in range")
    }

    pub fn is_wifi_picker(&self) -> bool {
        self.is_list(ListKind::Wifi)
    }

    /// Fill in a finished scan, keeping the selection on the same network
    /// when it is still in range.
    pub fn set_wifi_networks(&mut self, networks: &[crate::jwm::features::WifiNetwork]) {
        // The prompt's passphrase belongs to the selected SSID. A scan
        // started before the prompt may finish after it opened; replacing
        // the rows could retarget the typed secret if that SSID disappeared.
        // The polling caller still consumes this completed scan. A later
        // explicit rescan may refresh the list after the prompt has ended.
        if self.is_prompting_wifi_passphrase() {
            return;
        }
        let icons = wifi_icons_available();
        let rows = networks
            .iter()
            .map(|network| ListRow {
                key: network.ssid.clone(),
                text: wifi_picker_row(network, icons),
                data: RowData::Wifi {
                    secured: !network.is_open(),
                    armed: false,
                },
            })
            .collect();
        self.set_rows(ListKind::Wifi, rows);
    }

    /// The selected network: its SSID and whether it is secured.
    pub fn selected_wifi(&self) -> Option<(String, bool)> {
        let row = self.selected_row(ListKind::Wifi)?;
        match row.data {
            RowData::Wifi { secured, .. } => Some((row.key.clone(), secured)),
            _ => None,
        }
    }

    /// `d` on the highlighted network: arm it, or — already armed — hand its
    /// SSID back for the profile delete. Every row may name a saved profile;
    /// whether it actually does is `NetworkManager`'s answer, which the
    /// worker waits for and reports instead of guessing on the frame thread.
    pub fn plan_wifi_forget(&mut self) -> ForgetPlan {
        self.plan_list_forget(ListKind::Wifi, |data| matches!(data, RowData::Wifi { .. }))
    }

    /// Start prompting for the selected network's passphrase.
    pub fn prompt_wifi_passphrase(&mut self) {
        if let Self::ListPanel {
            kind: ListKind::Wifi,
            prompt: prompt @ None,
            rows,
            selected,
            message,
            ..
        } = self
            && *selected < rows.len()
        {
            disarm_list_rows(rows);
            *prompt = Some(PromptKind::Passphrase(Default::default()));
            message.clear();
        }
    }

    /// Whether the picker is currently asking for a passphrase.
    pub fn is_prompting_wifi_passphrase(&self) -> bool {
        matches!(
            self,
            Self::ListPanel {
                kind: ListKind::Wifi,
                prompt: Some(PromptKind::Passphrase(_)),
                ..
            }
        )
    }

    /// Whether any prompt is up — while one is, list navigation stays put so
    /// Home/End/Page keys cannot slide the rows out from under the question.
    pub fn is_prompting(&self) -> bool {
        self.notice_clear_pending().is_some()
            || matches!(
                self,
                Self::ListPanel {
                    prompt: Some(_),
                    ..
                }
            )
    }

    /// Validate before moving the secret to the worker. An invalid answer
    /// keeps the field active even if a failed join has created a profile.
    pub(crate) fn validate_wifi_passphrase(&mut self) -> bool {
        if let Self::ListPanel {
            prompt: Some(PromptKind::Passphrase(typed)),
            message,
            ..
        } = self
            && let Err(reason) = super::connectivity::check_passphrase(&typed.0)
        {
            *message = reason;
            return false;
        }
        true
    }

    pub(crate) fn clear_wifi_passphrase(&mut self) -> bool {
        let Self::ListPanel {
            kind: ListKind::Wifi,
            prompt: Some(PromptKind::Passphrase(typed)),
            message,
            ..
        } = self
        else {
            return false;
        };
        wipe_secret(&mut typed.0);
        message.clear();
        true
    }

    /// Take the typed passphrase, clearing the prompt. The caller owns the
    /// only copy afterwards and is responsible for wiping it.
    pub fn take_wifi_passphrase(&mut self) -> Option<String> {
        let Self::ListPanel { prompt, .. } = self else {
            return None;
        };
        match prompt.take() {
            Some(PromptKind::Passphrase(mut passphrase)) => Some(std::mem::take(&mut passphrase.0)),
            // Not ours (a pairing prompt): put it back untouched.
            other => {
                *prompt = other;
                None
            }
        }
    }

    /// Abandon the passphrase prompt, wiping what was typed.
    pub fn cancel_wifi_passphrase(&mut self) -> bool {
        let Self::ListPanel {
            kind: ListKind::Wifi,
            prompt: prompt @ Some(PromptKind::Passphrase(_)),
            message,
            ..
        } = self
        else {
            return false;
        };
        *prompt = None;
        message.clear();
        true
    }

    /// Replace the Wi-Fi picker's status line.
    pub fn set_wifi_message(&mut self, text: impl Into<String>) {
        self.set_list_message(ListKind::Wifi, text);
    }

    // --- Bluetooth picker ---

    /// Open the Bluetooth picker while its device list is being read.
    pub fn bluetooth_picker(message: impl Into<String>) -> Self {
        Self::open_list(ListKind::Bluetooth, message, "No remembered devices")
    }

    pub fn is_bluetooth_picker(&self) -> bool {
        self.is_list(ListKind::Bluetooth)
    }

    /// Fill in a finished device list, keeping the selection on the same
    /// device when it is still known.
    pub fn set_bluetooth_devices(&mut self, devices: &[crate::jwm::features::BluetoothDevice]) {
        let rows = devices
            .iter()
            .map(|device| ListRow {
                key: device.address.clone(),
                text: crate::jwm::features::connectivity::device_row(device),
                data: RowData::Bluetooth {
                    action: crate::jwm::features::connectivity::device_action(device),
                    name: device.name.clone(),
                    armed: false,
                },
            })
            .collect();
        self.set_rows(ListKind::Bluetooth, rows);
    }

    /// The selected device: its address, display name, and what activating it
    /// would do (`connect`, `disconnect`, or `pair`).
    pub fn selected_bluetooth(&self) -> Option<(String, String, &'static str)> {
        let row = self.selected_row(ListKind::Bluetooth)?;
        match &row.data {
            RowData::Bluetooth { action, name, .. } => {
                Some((row.key.clone(), name.clone(), action))
            }
            _ => None,
        }
    }

    /// `d` on the highlighted device: arm it, or — already armed — hand its
    /// address back for the bond removal. Only a bonded device arms: `pair`
    /// is the action a bond-less row carries (see
    /// [`crate::jwm::features::connectivity::device_action`]), and removing a
    /// device the controller never bonded would only make its beacon
    /// reappear on the next scan.
    pub fn plan_bluetooth_forget(&mut self) -> ForgetPlan {
        self.plan_list_forget(
            ListKind::Bluetooth,
            |data| matches!(data, RowData::Bluetooth { action, .. } if *action != "pair"),
        )
    }

    /// The shared two-press confirm over a list panel's rows: arm the
    /// highlighted row when `forgettable` allows it, or hand its key back
    /// when it was armed already. At most the highlighted row is ever armed;
    /// the arm is cleared across the list rather than assumed away.
    fn plan_list_forget(
        &mut self,
        wanted: ListKind,
        forgettable: fn(&RowData) -> bool,
    ) -> ForgetPlan {
        let Self::ListPanel {
            kind,
            rows,
            selected,
            ..
        } = self
        else {
            return ForgetPlan::Unavailable;
        };
        if *kind != wanted {
            return ForgetPlan::Unavailable;
        }
        let Some(row) = rows.get(*selected) else {
            return ForgetPlan::Unavailable;
        };
        if row.data.forget_armed() {
            let key = row.key.clone();
            rows[*selected].data.set_forget_armed(false);
            return ForgetPlan::Execute(key);
        }
        if !forgettable(&row.data) {
            return ForgetPlan::Unavailable;
        }
        disarm_list_rows(rows);
        rows[*selected].data.set_forget_armed(true);
        ForgetPlan::Armed
    }

    /// Replace the Bluetooth picker's status line.
    pub fn set_bluetooth_message(&mut self, text: impl Into<String>) {
        self.set_list_message(ListKind::Bluetooth, text);
    }

    /// Show a Bluetooth pairing prompt. The pairing session in `features`
    /// decides *when*; the panel only renders what it is told, and only while
    /// the Bluetooth picker is on screen.
    pub fn prompt_bluetooth_pairing(
        &mut self,
        prompt: &crate::jwm::features::pairing::PairingPrompt,
        device: &str,
    ) {
        let Self::ListPanel {
            kind,
            prompt: slot,
            message,
            ..
        } = self
        else {
            return;
        };
        if *kind != ListKind::Bluetooth {
            return;
        }
        let device = device.to_string();
        *slot = Some(match prompt {
            crate::jwm::features::pairing::PairingPrompt::Pin => PromptKind::Pin {
                typed: String::new(),
                device,
            },
            crate::jwm::features::pairing::PairingPrompt::Confirm { passkey } => {
                PromptKind::Confirm {
                    passkey: *passkey,
                    device,
                }
            }
            crate::jwm::features::pairing::PairingPrompt::Display { code } => PromptKind::Display {
                code: code.clone(),
                device,
            },
            crate::jwm::features::pairing::PairingPrompt::Authorize { service } => {
                PromptKind::Authorize {
                    device,
                    service: service.clone(),
                }
            }
        });
        message.clear();
    }

    /// The active pairing prompt, if the panel is showing one.
    pub fn pairing_prompt(&self) -> Option<&PromptKind> {
        match self {
            Self::ListPanel {
                kind: ListKind::Bluetooth,
                prompt: Some(prompt),
                ..
            } if prompt.is_pairing() => Some(prompt),
            _ => None,
        }
    }

    /// The PIN buffer, for validation before it is submitted.
    pub fn pairing_pin(&self) -> Option<&str> {
        match self.pairing_prompt() {
            Some(PromptKind::Pin { typed, .. }) => Some(typed.as_str()),
            _ => None,
        }
    }

    /// Take the typed PIN, clearing the prompt. The caller owns the only copy
    /// afterwards and is responsible for wiping it.
    pub fn take_pairing_pin(&mut self) -> Option<String> {
        let Self::ListPanel { prompt, .. } = self else {
            return None;
        };
        if !matches!(prompt, Some(PromptKind::Pin { .. })) {
            return None;
        }
        match prompt.take() {
            Some(PromptKind::Pin { typed, .. }) => Some(typed),
            other => {
                *prompt = other;
                None
            }
        }
    }

    /// Abandon a pairing prompt, wiping a half-typed PIN.
    pub fn cancel_pairing_prompt(&mut self) -> bool {
        let Self::ListPanel { prompt, .. } = self else {
            return false;
        };
        if !matches!(prompt, Some(prompt) if prompt.is_pairing()) {
            return false;
        }
        let Some(mut taken) = prompt.take() else {
            return false;
        };
        taken.wipe();
        true
    }

    // --- Music and video libraries ---

    pub fn media_library(
        kind: crate::jwm::features::media_library::MediaKind,
        catalog: Option<&crate::jwm::features::media_library::MediaCatalog>,
        scanning: bool,
    ) -> Self {
        use crate::jwm::features::media_library::MediaKind;
        let rows: Vec<_> = catalog
            .into_iter()
            .flat_map(|catalog| catalog.entries.iter())
            .map(|entry| ListRow {
                key: entry.path.clone(),
                text: format!(
                    "{}  {}",
                    if kind == MediaKind::Music {
                        "\u{f001}"
                    } else {
                        "\u{f008}"
                    },
                    entry.label
                ),
                data: RowData::MediaFile,
            })
            .collect();
        let source_rows = Some(rows.clone().into());
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: if kind == MediaKind::Music {
                ListKind::Music
            } else {
                ListKind::Video
            },
            rows,
            source_rows,
            notice_scope: None,
            clipboard_selection: None,
            row_icons: Vec::new(),
            selected: 0,
            message: if scanning {
                "Scanning media folders…".into()
            } else {
                catalog.map_or_else(
                    || "Scan unavailable; press F5 to retry".into(),
                    |catalog| catalog.message.clone(),
                )
            },
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "No media files found".into(),
        }
    }

    pub fn media_library_kind(&self) -> Option<crate::jwm::features::media_library::MediaKind> {
        use crate::jwm::features::media_library::MediaKind;
        match self {
            Self::ListPanel {
                kind: ListKind::Music,
                ..
            } => Some(MediaKind::Music),
            Self::ListPanel {
                kind: ListKind::Video,
                ..
            } => Some(MediaKind::Video),
            _ => None,
        }
    }

    pub fn is_music_library(&self) -> bool {
        self.is_list(ListKind::Music)
    }
    pub fn is_video_library(&self) -> bool {
        self.is_list(ListKind::Video)
    }

    /// Preserve typed queries and the selected file when an asynchronous scan
    /// completes, even when new recordings changed the sorted order.
    pub fn refresh_media_library(&mut self, mut next: Self) {
        if self.media_library_kind().is_none()
            || self.media_library_kind() != next.media_library_kind()
        {
            return;
        }
        let viewport = self.list_viewport_anchor();
        let Self::ListPanel {
            rows,
            selected,
            query,
            query_history,
            row_limit,
            ..
        } = self
        else {
            return;
        };
        let previous = rows.get(*selected).map(|row| row.key.clone());
        if let Self::ListPanel {
            query: next_query,
            query_history: next_history,
            row_limit: next_limit,
            ..
        } = &mut next
        {
            *next_limit = *row_limit;
            *next_query = std::mem::take(query);
            *next_history = std::mem::take(query_history);
        }
        next.refresh_matches();
        if let Self::ListPanel { rows, selected, .. } = &mut next {
            *selected = previous
                .and_then(|key| rows.iter().position(|row| row.key == key))
                .unwrap_or(0);
        }
        next.restore_list_viewport_anchor(viewport);
        *self = next;
    }

    /// Ctrl+Enter plays the visible filtered list, beginning with the selected
    /// file and wrapping once. Oversized lists remain errors, never truncations.
    pub fn media_library_paths(&self, all: bool) -> Vec<String> {
        let Self::ListPanel {
            kind: ListKind::Music | ListKind::Video,
            rows,
            selected,
            ..
        } = self
        else {
            return Vec::new();
        };
        if all {
            rows.iter()
                .cycle()
                .skip(*selected)
                .take(
                    rows.len()
                        .min(crate::jwm::features::media_library::MAX_QUEUE_FILES + 1),
                )
                .map(|row| row.key.clone())
                .collect()
        } else {
            rows.get(*selected)
                .map(|row| vec![row.key.clone()])
                .unwrap_or_default()
        }
    }

    // --- Wallpaper picker ---

    /// Build the wallpaper picker from a directory listing.
    pub fn wallpaper_picker(paths: &[std::path::PathBuf], current: &str, directory: &str) -> Self {
        let mut rows: Vec<ListRow> = crate::jwm::features::wallpaper::picker_rows(paths, current)
            .into_iter()
            .map(|(key, text)| ListRow {
                key,
                text,
                data: RowData::Wallpaper,
            })
            .collect();
        for (key, _, label) in crate::jwm::features::wallpaper::SCENE_CHOICES {
            let marker = if current == key { "\u{f00c}" } else { " " };
            rows.push(ListRow {
                key: key.into(),
                text: format!("\u{f0ac} {marker} {label}"),
                data: RowData::Wallpaper,
            });
        }
        // Start on the wallpaper already in use, so Escape-ing out of the
        // panel and reopening does not lose the user's place.
        let selected = rows.iter().position(|row| row.key == current).unwrap_or(0);
        let source_rows = Some(rows.clone().into());
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Wallpaper {
                live_available: false,
                scope: Default::default(),
                visible_rows: 12,
            },
            rows,
            row_icons: Vec::new(),
            source_rows,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: format!("No images in {directory}"),
        }
    }

    pub fn is_wallpaper_picker(&self) -> bool {
        self.wallpaper_scope().is_some()
    }

    pub(crate) fn wallpaper_target(&self) -> crate::jwm::features::wallpaper::WallpaperTarget {
        let Self::ListPanel {
            kind: ListKind::Wallpaper { .. },
            source_rows,
            rows,
            ..
        } = self
        else {
            return Default::default();
        };
        source_rows
            .as_deref()
            .unwrap_or(rows)
            .iter()
            .find_map(|row| crate::jwm::features::wallpaper::WallpaperTarget::from_key(&row.key))
            .unwrap_or_default()
    }

    /// Targets and placement controls live in the same immutable
    /// search source as image choices. Filtering cannot silently reset scope.
    pub(crate) fn set_wallpaper_astronomy_controls(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        connectors: &[String],
        target: &crate::jwm::features::wallpaper::WallpaperTarget,
    ) {
        use crate::jwm::features::wallpaper;
        let controls = wallpaper::astronomy_controls(behavior, target, connectors)
            .into_iter()
            .chain(crate::jwm::features::wallpaper_controls::rows(behavior))
            .map(|(key, text)| ListRow {
                key,
                text,
                data: RowData::Wallpaper,
            })
            .collect();
        let scene = wallpaper::current_target_scene(behavior, target, connectors);
        let current = wallpaper::SCENE_CHOICES
            .iter()
            .find_map(|(key, candidate, _)| (scene == Some(*candidate)).then_some(*key))
            .unwrap_or("");
        self.replace_wallpaper_controls(controls, current);
    }

    fn replace_wallpaper_controls(&mut self, controls: Vec<ListRow>, current: &str) {
        use crate::jwm::features::wallpaper;
        let viewport = self.list_viewport_anchor();
        let Self::ListPanel {
            kind: ListKind::Wallpaper { .. },
            source_rows,
            rows,
            selected,
            ..
        } = self
        else {
            return;
        };
        let highlighted = rows.get(*selected).map(|row| row.key.clone());
        let source = source_rows.as_deref().unwrap_or(rows);
        let images: Vec<_> = source
            .iter()
            .filter(|row| {
                !wallpaper::is_control_choice(&row.key) && !wallpaper::is_effect_choice(&row.key)
            })
            .cloned()
            .collect();
        let mut next =
            Vec::with_capacity(controls.len() + images.len() + wallpaper::SCENE_CHOICES.len());
        // Keep output scope first, then image controls and the library. Long
        // celestial control lists must not bury ordinary image choices.
        let (image_controls, controls): (Vec<_>, Vec<_>) = controls
            .into_iter()
            .partition(|row| crate::jwm::features::wallpaper_controls::is_choice(&row.key));
        let (placement, controls): (Vec<_>, Vec<_>) = controls.into_iter().partition(|row| {
            wallpaper::WallpaperTarget::from_key(&row.key).is_some()
                || row.key == "jwm-wallpaper:detail:scene"
                || row.key.starts_with("jwm-wallpaper:layout:")
        });
        next.extend(placement);
        next.extend(image_controls);
        next.extend(images);
        for (key, _, label) in wallpaper::SCENE_CHOICES {
            let marker = if key == current { "\u{f00c}" } else { " " };
            next.push(ListRow {
                key: key.into(),
                text: format!("\u{f0ac} {marker} {label}"),
                data: RowData::Wallpaper,
            });
        }
        next.extend(controls);
        *rows = next.clone();
        *source_rows = Some(next.into());
        *selected = highlighted
            .as_ref()
            .and_then(|key| rows.iter().position(|row| &row.key == key))
            .unwrap_or(0);
        self.refresh_matches();
        self.restore_list_viewport_anchor(viewport);
    }

    /// Adopt an asynchronous scan without discarding a filter typed while the
    /// folder was loading. Keep its highlighted result when that result still
    /// matches; an untouched picker opens on the effective configuration.
    pub(crate) fn refresh_wallpaper_picker(
        &mut self,
        paths: &[PathBuf],
        current: &str,
        directory: &str,
        status: String,
    ) {
        let viewport = self.list_viewport_anchor();
        let Some((kind @ ListKind::Wallpaper { scope, .. }, _, _)) = self.list_panel() else {
            return;
        };
        let (controls, scene_marker) = if let Self::ListPanel {
            source_rows, rows, ..
        } = self
        {
            let source = source_rows.as_deref().unwrap_or(rows);
            let controls: Vec<_> = source
                .iter()
                .filter(|row| crate::jwm::features::wallpaper::is_control_choice(&row.key))
                .cloned()
                .collect();
            let marker = source
                .iter()
                .find(|row| {
                    crate::jwm::features::wallpaper::is_effect_choice(&row.key)
                        && row.text.contains('\u{f00c}')
                })
                .map(|row| row.key.clone())
                .unwrap_or_default();
            (controls, marker)
        } else {
            (Vec::new(), String::new())
        };
        let Self::ListPanel {
            kind: ListKind::Wallpaper { .. },
            query,
            query_history,
            rows,
            selected,
            ..
        } = self
        else {
            return;
        };
        let highlighted =
            (!query.is_empty() || !controls.is_empty() || scope != Default::default())
                .then(|| rows.get(*selected).map(|row| row.key.clone()))
                .flatten();
        let query = std::mem::take(query);
        let mut next = Self::wallpaper_picker(paths, current, directory);
        if !controls.is_empty() {
            next.replace_wallpaper_controls(controls, &scene_marker);
        }
        if let Self::ListPanel {
            query: next_query,
            query_history: next_history,
            kind: next_kind,
            message,
            ..
        } = &mut next
        {
            *next_kind = kind;
            *next_query = query;
            *next_history = std::mem::take(query_history);
            *message = status;
        }
        next.refresh_matches();
        if let Self::ListPanel { rows, selected, .. } = &mut next
            && let Some(key) = highlighted
            && let Some(index) = rows.iter().position(|row| row.key == key)
        {
            *selected = index;
        }
        next.restore_list_viewport_anchor(viewport);
        *self = next;
    }

    /// Full retained image library, independent of the current search and
    /// excluding control/effect identities that are never image filenames.
    pub(crate) fn wallpaper_image_paths(&self) -> Vec<String> {
        let Self::ListPanel {
            kind: ListKind::Wallpaper { .. },
            source_rows,
            rows,
            ..
        } = self
        else {
            return Vec::new();
        };
        source_rows
            .as_deref()
            .unwrap_or(rows)
            .iter()
            .filter(|row| {
                !crate::jwm::features::wallpaper::is_control_choice(&row.key)
                    && !crate::jwm::features::wallpaper::is_effect_choice(&row.key)
            })
            .map(|row| row.key.clone())
            .collect()
    }

    /// Image path for the side preview. Effect identities never reach the
    /// image decoder; applying a choice uses `selected_wallpaper_choice`.
    pub fn selected_wallpaper(&self) -> Option<&str> {
        self.selected_wallpaper_choice().filter(|key| {
            !crate::jwm::features::wallpaper::is_effect_choice(key)
                && !crate::jwm::features::wallpaper::is_control_choice(key)
        })
    }

    /// Selection identity for committing; unlike the preview this includes effects.
    pub(crate) fn selected_wallpaper_choice(&self) -> Option<&str> {
        let (ListKind::Wallpaper { .. }, rows, selected) = self.list_panel()? else {
            return None;
        };
        Some(&rows.get(selected)?.key)
    }

    // --- Theme picker ---

    /// Build the Theme picker from the known `appearance.ui_theme` allowlist.
    pub fn theme_picker(current: &str) -> Self {
        let rows: Vec<ListRow> = crate::config::KNOWN_UI_THEMES
            .iter()
            .map(|&theme| ListRow {
                key: theme.to_string(),
                text: crate::jwm::features::shell_hub::theme_picker_row(theme, current),
                data: RowData::Theme,
            })
            .collect();
        let selected = rows.iter().position(|row| row.key == current).unwrap_or(0);
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Theme,
            rows,
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: "Global appearance · Enter saves; Ctrl+Enter changes this session only".into(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "No themes".to_string(),
        }
    }

    pub(crate) fn selected_appearance_choice(&self) -> Option<&str> {
        let (ListKind::Theme | ListKind::Appearance { .. }, rows, selected) = self.list_panel()?
        else {
            return None;
        };
        rows.get(selected).map(|row| row.key.as_str())
    }

    pub fn is_theme_picker(&self) -> bool {
        self.is_list(ListKind::Theme) || self.is_appearance_picker()
    }

    /// The theme id the selection rests on — what Enter would apply.
    pub fn selected_theme(&self) -> Option<&str> {
        self.selected_appearance_choice()
            .filter(|theme| crate::config::KNOWN_UI_THEMES.contains(theme))
    }

    // --- Audio device pickers ---

    /// Build a device picker for one end of the audio pipeline, starting on
    /// the device already in use so reopening the panel keeps the user's
    /// place.
    pub fn audio_picker(
        direction: crate::jwm::features::system_controls::AudioDirection,
        devices: &[crate::jwm::features::system_controls::AudioDevice],
    ) -> Self {
        let rows: Vec<ListRow> = devices
            .iter()
            .map(|device| ListRow {
                key: device.id.clone(),
                text: crate::jwm::features::system_controls::device_row(device),
                data: RowData::AudioDevice,
            })
            .collect();
        let selected = devices
            .iter()
            .position(|device| device.is_default)
            .unwrap_or(0);
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: Self::audio_kind(direction),
            rows,
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: format!("No audio {} devices to choose from", direction.label()),
        }
    }

    fn audio_kind(direction: crate::jwm::features::system_controls::AudioDirection) -> ListKind {
        match direction {
            crate::jwm::features::system_controls::AudioDirection::Output => ListKind::AudioOutput,
            crate::jwm::features::system_controls::AudioDirection::Input => ListKind::AudioInput,
        }
    }

    /// Which audio picker is open, if either.
    pub fn audio_picker_direction(
        &self,
    ) -> Option<crate::jwm::features::system_controls::AudioDirection> {
        use crate::jwm::features::system_controls::AudioDirection;
        match self {
            Self::ListPanel {
                kind: ListKind::AudioOutput,
                ..
            } => Some(AudioDirection::Output),
            Self::ListPanel {
                kind: ListKind::AudioInput,
                ..
            } => Some(AudioDirection::Input),
            _ => None,
        }
    }

    /// The device the selection rests on, as the audio tool identifies it.
    pub fn selected_audio_device(&self) -> Option<String> {
        let kind = Self::audio_kind(self.audio_picker_direction()?);
        Some(self.selected_row(kind)?.key.clone())
    }

    /// Replace an audio picker's rows after a switch, so the marker moves to
    /// the device that actually took effect.
    pub fn set_audio_devices(
        &mut self,
        direction: crate::jwm::features::system_controls::AudioDirection,
        devices: &[crate::jwm::features::system_controls::AudioDevice],
    ) {
        let rows = devices
            .iter()
            .map(|device| ListRow {
                key: device.id.clone(),
                text: crate::jwm::features::system_controls::device_row(device),
                data: RowData::AudioDevice,
            })
            .collect();
        self.set_rows(Self::audio_kind(direction), rows);
    }

    /// Replace an audio picker's status line.
    pub fn set_audio_message(
        &mut self,
        direction: crate::jwm::features::system_controls::AudioDirection,
        text: impl Into<String>,
    ) {
        self.set_list_message(Self::audio_kind(direction), text);
    }

    // --- Media players picker ---

    /// Build the Players picker from the bridge's last sweep list, starting on
    /// the player already pinned so reopening keeps the user's place. Row
    /// keys stay bus suffixes (cycle/select); text prefers Identity and a
    /// status cue when `player_details` arrived.
    pub fn media_players_picker(state: &crate::jwm::features::MediaState) -> Self {
        let rows: Vec<ListRow> = state
            .players
            .iter()
            .map(|name| ListRow {
                key: name.clone(),
                text: crate::jwm::features::media::player_picker_row(
                    name,
                    state.player_detail(name),
                    name == &state.player,
                ),
                data: RowData::MediaPlayer,
            })
            .collect();
        let selected = rows
            .iter()
            .position(|row| row.key == state.player)
            .unwrap_or(0);
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::MediaPlayers,
            rows,
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "No media players to choose from".to_string(),
        }
    }

    pub fn is_media_players_picker(&self) -> bool {
        self.is_list(ListKind::MediaPlayers)
    }

    /// The MPRIS bus suffix the selection rests on — what Enter would pin.
    pub fn selected_media_player(&self) -> Option<&str> {
        Some(self.selected_row(ListKind::MediaPlayers)?.key.as_str())
    }

    /// Replace the Players picker's rows after a status push, holding the
    /// selection on the same suffix when it survived the refresh.
    pub fn set_media_players(&mut self, state: &crate::jwm::features::MediaState) {
        let rows = state
            .players
            .iter()
            .map(|name| ListRow {
                key: name.clone(),
                text: crate::jwm::features::media::player_picker_row(
                    name,
                    state.player_detail(name),
                    name == &state.player,
                ),
                data: RowData::MediaPlayer,
            })
            .collect();
        self.set_rows(ListKind::MediaPlayers, rows);
    }

    // --- Window switcher ---

    /// The Alt+Tab MRU switcher. `rows` is the snapshot taken when the
    /// gesture started and `selected` the row its direction picked; from
    /// there on the switcher's own key path steps the highlight.
    pub fn window_switcher(rows: Vec<ListRow>, selected: usize) -> Self {
        Self::window_switcher_with_icons(rows, Vec::new(), selected)
    }

    /// The switcher with per-row icon paths resolved from each window's
    /// class. `row_icons` aligns with `rows`; a row whose class resolved to
    /// nothing keeps a `None` and draws exactly as before — its generic glyph
    /// prefix stays, there is no empty hole. Test and compact callers without
    /// icons keep using [`Self::window_switcher`].
    pub fn window_switcher_with_icons(
        rows: Vec<ListRow>,
        row_icons: Vec<Option<String>>,
        selected: usize,
    ) -> Self {
        Self::switcher_with_icons(ListKind::WindowSwitcher, rows, row_icons, selected)
    }

    pub(crate) fn switcher_with_icons(
        kind: ListKind,
        rows: Vec<ListRow>,
        row_icons: Vec<Option<String>>,
        selected: usize,
    ) -> Self {
        debug_assert!(kind.is_switcher());
        debug_assert!(
            row_icons.is_empty() || row_icons.len() == rows.len(),
            "switcher row icons align with the rows or are absent"
        );
        Self::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind,
            rows,
            row_icons,
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            // The opener no-ops on an empty list, so this line never renders.
            empty: "No windows".to_string(),
        }
    }

    pub(crate) fn set_switcher_card_capacity(&mut self, capacity: usize) {
        let capacity = capacity.clamp(1, MAX_CARDS);
        if let Self::ListPanel {
            kind: ListKind::SwitcherCards {
                capacity: current, ..
            },
            list_scroll,
            ..
        } = self
            && *current != capacity
        {
            *current = capacity;
            // A width change creates a new viewport. Keyboard selection still
            // owns its identity, while subsequent digits pin the new page.
            *list_scroll = None;
        }
    }

    pub(crate) fn switcher_card_rows(&self) -> Option<(bool, &[ListRow], std::ops::Range<usize>)> {
        let Self::ListPanel {
            kind: ListKind::SwitcherCards {
                application_only, ..
            },
            rows,
            ..
        } = self
        else {
            return None;
        };
        let slice = self.rendered_panel_slice();
        Some((
            *application_only,
            rows,
            slice.first..slice.first + slice.rendered,
        ))
    }

    pub fn is_window_switcher(&self) -> bool {
        matches!(self, Self::ListPanel { kind, .. } if kind.is_switcher())
    }

    /// Both parts of the highlighted row's frozen identity.
    pub(crate) fn selected_switcher_target(&self) -> Option<(u64, ClientKey)> {
        let Self::ListPanel { kind, .. } = self else {
            return None;
        };
        if !kind.is_switcher() {
            return None;
        }
        match &self.selected_row(*kind)?.data {
            RowData::WindowSwitcher { window, client_key } => Some((*window, *client_key)),
            _ => None,
        }
    }

    /// The highlighted row's raw ID without its managed instance.
    pub fn selected_switcher_window(&self) -> Option<u64> {
        self.selected_switcher_target().map(|(window, _)| window)
    }

    /// Build the session menu from what this machine can actually do.
    pub fn session_menu() -> Self {
        Self::SessionMenu {
            entries: crate::jwm::features::session::available_actions(
                crate::jwm::features::session::hibernate_supported(),
            ),
            selected: 0,
            armed: false,
        }
    }

    pub fn is_session_menu(&self) -> bool {
        matches!(self, Self::SessionMenu { .. })
    }

    /// Activate the selected row, returning the action only once it is
    /// confirmed. Destructive rows arm on the first Enter and run on the
    /// second, so a stray keystroke cannot end the session.
    pub fn activate_session_entry(&mut self) -> Option<crate::jwm::features::SessionAction> {
        let Self::SessionMenu {
            entries,
            selected,
            armed,
        } = self
        else {
            return None;
        };
        let action = *entries.get(*selected)?;
        if action.needs_confirmation() && !*armed {
            *armed = true;
            return None;
        }
        *armed = false;
        Some(action)
    }

    /// State changes must not reposition the accessory in a proportional font.
    #[cfg(test)]
    pub(crate) fn dnd_label_width(row: &str, mut measure: impl FnMut(&str) -> u32) -> Option<u32> {
        let (label, state) = row.rsplit_once('[')?;
        if state != " on ]" && state != " off ]" {
            return None;
        }
        let label = label.trim_end_matches(' ');
        let measure_on = measure(&Self::dnd_text(label, true));
        let measure_off = measure(&Self::dnd_text(label, false));
        Some(measure_on.max(measure_off))
    }

    /// Measure the exact `[start, width]` pixel span of a trailing `[ on ]` or
    /// `[ off ]` badge inside a binary Quick Settings row texture.
    pub(crate) fn toggle_badge_span(
        row: &str,
        mut measure: impl FnMut(&str) -> u32,
    ) -> Option<[f32; 2]> {
        let (prefix, state) = row.rsplit_once('[')?;
        if state != " on ]" && state != " off ]" {
            return None;
        }
        let prefix_w = measure(prefix) as f32;
        let total_w = measure(row) as f32;
        let start = (prefix_w - TEXT_PAD).max(0.0);
        let width = (total_w - prefix_w).max(0.0);
        (start > 0.0 && width >= 12.0).then_some([start, width])
    }

    /// Collect all visible binary toggle switches (`NightLight`, `DoNotDisturb`,
    /// `Caffeine`) for native pill rendering.
    pub(crate) fn toggle_switches(
        &self,
        items: &[String],
        font_description: &str,
        pixel_size: f32,
    ) -> Vec<crate::backend::api::SystemUiSwitch> {
        let Self::ControlCenter { entries, .. } = self else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(3);
        for (row, text) in items.iter().enumerate() {
            let Some(target) = self.visible_row_target(row) else {
                continue;
            };
            let Some(entry) = entries.get(target) else {
                continue;
            };
            let slot = match entry.kind {
                ControlKind::NightLight => 0,
                ControlKind::DoNotDisturb => 1,
                ControlKind::Caffeine => 2,
                _ => continue,
            };
            let Some(span) = Self::toggle_badge_span(text, |s| {
                crate::backend::compositor_font::measure_ui_text_width(
                    s,
                    font_description,
                    pixel_size,
                )
            }) else {
                continue;
            };
            out.push(crate::backend::api::SystemUiSwitch {
                slot,
                row,
                on: entry.enabled,
                span,
            });
        }
        out
    }

    /// Collect mini palette preview swatches for visible Theme picker rows.
    pub(crate) fn theme_swatches(
        &self,
        items: &[String],
        current_theme: &str,
        default_accent: [f32; 4],
        font_description: &str,
        pixel_size: f32,
    ) -> Vec<crate::backend::api::SystemUiThemeSwatch> {
        let Self::ListPanel {
            kind: ListKind::Theme | ListKind::Appearance { .. },
            rows,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(crate::config::KNOWN_UI_THEMES.len());
        for (visual_row, text) in items.iter().enumerate() {
            let Some(target) = self.visible_row_target(visual_row) else {
                continue;
            };
            let Some(row) = rows.get(target) else {
                continue;
            };
            if !crate::config::KNOWN_UI_THEMES.contains(&row.key.as_str()) {
                continue;
            }
            let theme_id =
                crate::backend::compositor_common::ui_theme::UiTheme::from_config(&row.key);
            let palette = theme_id.palette();
            let label_width = crate::backend::compositor_font::measure_ui_text_width(
                text,
                font_description,
                pixel_size,
            );
            out.push(crate::backend::api::SystemUiThemeSwatch {
                row: visual_row,
                label_width,
                surface: palette.swatch_surface(),
                accent: palette.swatch_accent(theme_id, default_accent),
                ink: crate::backend::compositor_common::ui_theme::UiPalette::ink(
                    palette.item_ink,
                    0.85,
                ),
                is_glass: palette.glass.is_some(),
                is_current: row.key == current_theme,
            });
        }
        out
    }

    /// Collect live color preview swatches for visible Clipboard rows whose
    /// copied text is a supported color literal.
    pub(crate) fn clipboard_color_swatches(
        &self,
        history: &crate::jwm::features::ClipboardHistory,
        items: &[String],
        font_description: &str,
        pixel_size: f32,
    ) -> Vec<crate::backend::api::SystemUiThemeSwatch> {
        let Self::ListPanel {
            kind: ListKind::Clipboard,
            rows,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (visual_row, text) in items.iter().enumerate() {
            let Some(target) = self.visible_row_target(visual_row) else {
                continue;
            };
            let Some(crate::jwm::features::ClipboardEntry::Text { text: raw, .. }) = rows
                .get(target)
                .and_then(|row| history.entry_by_id(row.key.parse().ok()?))
            else {
                continue;
            };
            let Some(rgba) = crate::jwm::features::clipboard::parse_color_literal(raw) else {
                continue;
            };
            let label_width = crate::backend::compositor_font::measure_ui_text_width(
                text,
                font_description,
                pixel_size,
            );
            out.push(crate::backend::api::SystemUiThemeSwatch {
                row: visual_row,
                label_width,
                surface: rgba,
                accent: rgba,
                ink: [rgba[0], rgba[1], rgba[2], 0.0],
                is_glass: rgba[3] < 0.99,
                is_current: false,
            });
        }
        out
    }

    /// Collect horizontal section-header rules for visible Shell Hub headings.
    pub(crate) fn section_rules(
        &self,
        items: &[String],
        font_description: &str,
        pixel_size: f32,
    ) -> Vec<crate::backend::api::SystemUiSectionRule> {
        let Self::ControlCenter {
            shell_hub: true, ..
        } = self
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (row, text) in items.iter().enumerate() {
            if self.visible_row_target(row).is_some() || !text.starts_with("  \u{2500}\u{2500} ") {
                continue;
            }
            let label_width = crate::backend::compositor_font::measure_ui_text_width(
                text,
                font_description,
                pixel_size,
            );
            out.push(crate::backend::api::SystemUiSectionRule { row, label_width });
        }
        out
    }

    fn dnd_text(label: &str, enabled: bool) -> String {
        let state = if enabled { "[ on ]" } else { "[ off ]" };
        format!("{label}{state:>23}")
    }

    /// Render one control-center row. Rows whose content is not derived from
    /// `percent`/`enabled` carry it pre-rendered in `label`.
    fn control_row_text(entry: &ControlEntry) -> String {
        match entry.kind {
            ControlKind::Shell(_)
            | ControlKind::Media
            | ControlKind::Battery
            | ControlKind::Cpu
            | ControlKind::Memory
            | ControlKind::NetworkThroughput
            | ControlKind::PowerProfile
            | ControlKind::BarPosition
            | ControlKind::BarThickness
            | ControlKind::BarPadding
            | ControlKind::Network
            | ControlKind::Bluetooth
            | ControlKind::AudioOutput
            | ControlKind::AudioInput => entry.label.clone(),
            ControlKind::Volume | ControlKind::Brightness => {
                slider_row_text(entry.kind, entry.percent, entry.enabled)
            }
            ControlKind::NightLight => format!(
                "\u{f186}  Night Light{:>26}",
                if entry.enabled { "[ on ]" } else { "[ off ]" }
            ),
            ControlKind::DoNotDisturb => Self::dnd_text("\u{f1f6}  Do Not Disturb", entry.enabled),
            ControlKind::Caffeine => format!(
                "\u{f0f4}  Caffeine{:>29}",
                if entry.enabled { "[ on ]" } else { "[ off ]" }
            ),
            ControlKind::LockScreen => "\u{f023}  Lock Screen".to_string(),
            ControlKind::LockMonitor => "\u{f108}  Lock This Monitor".to_string(),
            // The row carries its own text: which monitor it would ask for
            // is not derivable from the kind.
            ControlKind::UnlockMonitor => entry.label.clone(),
            ControlKind::Session => "\u{f011}  Session\u{2026}".to_string(),
        }
    }

    /// Activate the selected control, returning it only once confirmed.
    /// Rows that need confirming arm on the first Enter and fire on the
    /// second; everything else fires immediately.
    pub fn activate_control(&mut self) -> Option<ControlKind> {
        let Self::ControlCenter {
            entries,
            selected,
            armed,
            ..
        } = self
        else {
            return None;
        };
        let entry = entries.get(*selected)?;
        if needs_confirmation(entry.kind, entry.enabled) && !*armed {
            *armed = true;
            return None;
        }
        *armed = false;
        Some(entry.kind)
    }

    /// Whether the selected control row is armed for confirmation.
    pub fn control_is_armed(&self) -> bool {
        matches!(self, Self::ControlCenter { armed: true, .. })
    }

    /// Put the selection back on a rebuilt control center, clamped in case the
    /// row count shrank (a player that went away drops the media row).
    pub fn restore_control_selection(&mut self, previous: usize) {
        if let Self::ControlCenter {
            entries, selected, ..
        } = self
        {
            *selected = previous.min(entries.len().saturating_sub(1));
        }
    }

    /// Restore a selection across a topology-changing rebuild.
    ///
    /// Background control discovery can insert Volume/Audio/Profile rows in
    /// front of the old numeric index. Identity wins so Enter keeps targeting
    /// the same action; the index is only a fallback when that hardware row
    /// genuinely disappeared.
    pub fn restore_control_selection_kind(
        &mut self,
        previous_kind: Option<ControlKind>,
        previous_index: usize,
    ) {
        if let Self::ControlCenter {
            entries, selected, ..
        } = self
        {
            *selected = previous_kind
                .and_then(|kind| entries.iter().position(|entry| entry.kind == kind))
                .unwrap_or_else(|| previous_index.min(entries.len().saturating_sub(1)));
        }
    }

    /// The control the selection currently rests on, if the panel is open.
    pub fn selected_control(&self) -> Option<ControlKind> {
        let Self::ControlCenter {
            entries, selected, ..
        } = self
        else {
            return None;
        };
        entries.get(*selected).map(|entry| entry.kind)
    }

    /// The control rendered at a visible row, when this panel is the control
    /// center and the row carries an entry (section headings have none).
    #[must_use]
    pub fn control_at_visible_row(&self, visual_row: usize) -> Option<ControlKind> {
        let Self::ControlCenter { entries, .. } = self else {
            return None;
        };
        let target = self.visible_row_target(visual_row)?;
        entries.get(target).map(|entry| entry.kind)
    }

    /// What a wheel click does in the control center: over a Volume/
    /// Brightness slider it adjusts that value; over Power Profile it
    /// cycles (same signed `SLIDER_STEP` the keys use). Anywhere else the
    /// caller browses the list. Wheel-up arrives as `direction < 0` and
    /// raises / advances, matching the keys.
    #[must_use]
    pub fn wheel_slider_step(
        &self,
        visual_row: usize,
        direction: isize,
    ) -> Option<(ControlKind, i32)> {
        let kind = self.control_at_visible_row(visual_row)?;
        if !matches!(
            kind,
            ControlKind::Volume
                | ControlKind::Brightness
                | ControlKind::PowerProfile
                | ControlKind::BarPosition
                | ControlKind::BarThickness
                | ControlKind::BarPadding
        ) {
            return None;
        }
        Some((kind, -direction.signum() as i32 * SLIDER_STEP))
    }

    /// Click-to-position: the value a pointer press at `text_x` — the press's
    /// offset into the row's text texture — sets on the slider at
    /// `visual_row`, when the press lands on the bar itself. `None` for
    /// non-slider rows and for presses on the row's icon, label or value,
    /// which keep the row's ordinary click (Volume's mute toggle).
    #[must_use]
    pub fn slider_press_at_visible_row(
        &self,
        visual_row: usize,
        text_x: f32,
        font_description: &str,
        pixel_size: f32,
    ) -> Option<(ControlKind, u8)> {
        let Self::ControlCenter { entries, .. } = self else {
            return None;
        };
        let entry = entries.get(self.visible_row_target(visual_row)?)?;
        if let Some(grid) = self.hub_grid() {
            if !matches!(entry.kind, ControlKind::Brightness | ControlKind::Volume) {
                return None;
            }
            return grid
                .slider_value(text_x, false)
                .map(|value| (entry.kind, value));
        }
        let value = slider_value_from_x(
            entry.kind,
            entry.percent,
            entry.enabled,
            text_x,
            font_description,
            pixel_size,
            false,
        )?;
        Some((entry.kind, value))
    }

    /// Measure the same span the selected kind accepts for a pointer press.
    pub(crate) fn control_rail(
        &self,
        kind: ControlKind,
        rows: usize,
        font_description: &str,
        pixel_size: f32,
        pressed: bool,
    ) -> Option<crate::backend::api::SystemUiControlRail> {
        let Self::ControlCenter { entries, .. } = self else {
            return None;
        };
        (0..rows).find_map(|row| {
            let entry = entries.get(self.visible_row_target(row)?)?;
            if entry.kind != kind {
                return None;
            }
            let span = if let Some(grid) = self.hub_grid() {
                grid.rail
            } else {
                let (start, span) = slider_track_span(
                    entry.kind,
                    entry.percent,
                    entry.enabled,
                    font_description,
                    pixel_size,
                )?;
                [start, span]
            };
            Some(crate::backend::api::SystemUiControlRail {
                row,
                span,
                percent: if kind == ControlKind::Volume && entry.enabled {
                    0
                } else {
                    entry.percent
                },
                pressed,
            })
        })
    }

    /// The value a drag's `text_x` implies for `kind`'s slider, pegged to the
    /// bar's ends so a drag that runs off the bar — or off the card — keeps
    /// tracking. Read from the entry's current state, so the geometry follows
    /// the icon swap of a mid-drag unmute.
    #[must_use]
    pub fn slider_drag_value(
        &self,
        kind: ControlKind,
        text_x: f32,
        font_description: &str,
        pixel_size: f32,
    ) -> Option<u8> {
        let Self::ControlCenter { entries, .. } = self else {
            return None;
        };
        let entry = entries.iter().find(|entry| entry.kind == kind)?;
        if let Some(grid) = self.hub_grid() {
            return grid.slider_value(text_x, true);
        }
        slider_value_from_x(
            kind,
            entry.percent,
            entry.enabled,
            text_x,
            font_description,
            pixel_size,
            true,
        )
    }

    /// Write back the live value of one control row after a side effect.
    pub fn update_control(&mut self, kind: ControlKind, percent: u8, enabled: bool) {
        self.update_hub_rows(kind, |entry| {
            entry.percent = percent;
            entry.enabled = enabled;
        });
    }

    /// Whether any unlocked card-based system UI panel is active and eligible
    /// for per-output HiDPI presentation scaling. Lock screens, the layout
    /// filmstrip, and the tags overview keep their own physical geometry.
    #[must_use]
    pub(crate) fn uses_output_scale(&self) -> bool {
        self.is_active()
            && !self.is_locked()
            && self.layout_picker().is_none()
            && self.tags_overview().is_none()
    }

    /// Whether the control center is the panel on screen.
    #[must_use]
    pub(crate) fn shell_hub_uses_output_scale(&self) -> bool {
        matches!(
            self,
            Self::ControlCenter {
                shell_hub: true,
                ..
            }
        )
    }

    pub(crate) fn set_shell_hub_height_budget(
        &mut self,
        logical_height: Option<f32>,
        font_px: f32,
    ) {
        if let Self::ControlCenter {
            shell_hub: true,
            visible_lines,
            ..
        } = self
        {
            // The find field reserves an additional line and inset in list mode.
            *visible_lines = shell_hub_row_budget(
                logical_height.map(|height| (height - font_px * 1.5 - 36.).max(1.)),
                font_px,
            );
        }
    }

    pub fn is_control_center(&self) -> bool {
        matches!(self, Self::ControlCenter { .. })
    }

    /// Retype one row's pre-rendered label, leaving every other row alone.
    ///
    /// A stable row can be retyped without rebuilding/rerasterizing unrelated
    /// sections. A row that is not there is not an error — the caller performs
    /// a cache-only topology rebuild when hardware presence changes.
    pub fn update_control_label(&mut self, kind: ControlKind, label: String) {
        self.update_hub_rows(kind, |entry| entry.label.clone_from(&label));
    }

    pub fn info(title: impl Into<String>, lines: Vec<String>) -> Self {
        Self::shortcut_guide(
            title,
            lines
                .into_iter()
                .map(|action| crate::backend::api::ShortcutRow {
                    keys: String::new(),
                    action,
                    scope: crate::backend::api::ShortcutScope::All,
                })
                .collect(),
        )
    }

    pub(crate) fn shortcut_guide(
        title: impl Into<String>,
        lines: Vec<crate::backend::api::ShortcutRow>,
    ) -> Self {
        let matches = (0..lines.len()).collect();
        Self::Info {
            visible_rows: 28,
            list_scroll: None,
            title: title.into(),
            // Plain informational lists have no binding groups.
            scope: lines
                .iter()
                .any(|row| !row.keys.is_empty())
                .then_some(crate::backend::api::ShortcutScope::All),
            lines,
            query: String::new(),
            query_history: Default::default(),
            matches,
            offset: 0,
        }
    }

    #[must_use]
    pub fn monitor_layout(mut entries: Vec<MonitorLayoutEntry>) -> Self {
        normalize_monitor_positions(&mut entries);
        Self::MonitorLayout {
            entries,
            selected: 0,
            reference: 1,
            message: String::new(),
        }
    }

    pub fn cycle_monitor(&mut self, delta: isize) {
        let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        else {
            return;
        };
        if entries.len() < 2 {
            return;
        }
        let previous = *selected;
        *selected = cycle_index(*selected, entries.len(), delta);
        if *reference == *selected {
            *reference = previous;
        }
        message.clear();
    }

    pub fn cycle_monitor_reference(&mut self, delta: isize) {
        let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        else {
            return;
        };
        if entries.len() < 2 {
            return;
        }
        // References cycle through the other outputs; the target never
        // consumes a step, including when delta skips multiple candidates.
        let candidates: Vec<usize> = (0..entries.len())
            .filter(|index| *index != *selected)
            .collect();
        let current = candidates
            .iter()
            .position(|index| *index == *reference)
            .unwrap_or(0);
        *reference = candidates[cycle_index(current, candidates.len(), delta)];
        message.clear();
    }

    pub fn place_monitor(&mut self, direction: MonitorDirection) {
        let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        else {
            return;
        };
        let Some(anchor) = entries.get(*reference).cloned() else {
            return;
        };
        let Some(target) = entries.get_mut(*selected) else {
            return;
        };
        match direction {
            MonitorDirection::Left => {
                target.x = anchor.x.saturating_sub(target.width);
                target.y = anchor.y;
            }
            MonitorDirection::Right => {
                target.x = anchor.x.saturating_add(anchor.width);
                target.y = anchor.y;
            }
            MonitorDirection::Above => {
                target.x = anchor.x;
                target.y = anchor.y.saturating_sub(target.height);
            }
            MonitorDirection::Below => {
                target.x = anchor.x;
                target.y = anchor.y.saturating_add(anchor.height);
            }
        }
        normalize_monitor_positions(entries);
        message.clear();
    }

    /// Move the selected monitor along the cross axis while preserving its
    /// attached side relative to the reference monitor.
    pub fn fine_tune_monitor(&mut self, direction: MonitorDirection, pixels: i32) {
        let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        else {
            return;
        };
        let Some(anchor) = entries.get(*reference).cloned() else {
            return;
        };
        let Some(target_snapshot) = entries.get(*selected).cloned() else {
            return;
        };
        let Some(attachment) = monitor_attachment(&target_snapshot, &anchor) else {
            *message = "Place the target with an arrow key before fine tuning".into();
            return;
        };
        let Some(target) = entries.get_mut(*selected) else {
            return;
        };
        let pixels = pixels.max(1);
        let adjusted = match (attachment, direction) {
            (MonitorDirection::Left | MonitorDirection::Right, MonitorDirection::Above) => {
                target.y = target.y.saturating_sub(pixels);
                true
            }
            (MonitorDirection::Left | MonitorDirection::Right, MonitorDirection::Below) => {
                target.y = target.y.saturating_add(pixels);
                true
            }
            (MonitorDirection::Above | MonitorDirection::Below, MonitorDirection::Left) => {
                target.x = target.x.saturating_sub(pixels);
                true
            }
            (MonitorDirection::Above | MonitorDirection::Below, MonitorDirection::Right) => {
                target.x = target.x.saturating_add(pixels);
                true
            }
            (MonitorDirection::Left | MonitorDirection::Right, _) => {
                *message = "Left/right attachment is locked; fine-tune with Up/Down".into();
                false
            }
            (MonitorDirection::Above | MonitorDirection::Below, _) => {
                *message = "Above/below attachment is locked; fine-tune with Left/Right".into();
                false
            }
        };
        if adjusted {
            normalize_monitor_positions(entries);
            message.clear();
        }
    }

    pub fn align_monitor_start(&mut self) {
        self.align_monitor(MonitorAlignment::Start);
    }

    pub fn align_monitor_center(&mut self) {
        self.align_monitor(MonitorAlignment::Center);
    }

    pub fn align_monitor_end(&mut self) {
        self.align_monitor(MonitorAlignment::End);
    }

    fn align_monitor(&mut self, alignment: MonitorAlignment) {
        let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        else {
            return;
        };
        let Some(anchor) = entries.get(*reference).cloned() else {
            return;
        };
        let Some(target_snapshot) = entries.get(*selected).cloned() else {
            return;
        };
        let Some(attachment) = monitor_attachment(&target_snapshot, &anchor) else {
            *message = "Place the target with an arrow key before aligning".into();
            return;
        };
        let Some(target) = entries.get_mut(*selected) else {
            return;
        };
        match attachment {
            MonitorDirection::Left | MonitorDirection::Right => {
                target.y = aligned_position(anchor.y, anchor.height, target.height, alignment);
            }
            MonitorDirection::Above | MonitorDirection::Below => {
                target.x = aligned_position(anchor.x, anchor.width, target.width, alignment);
            }
        }
        normalize_monitor_positions(entries);
        message.clear();
    }

    #[must_use]
    pub fn monitor_layout_entries(&self) -> Option<&[MonitorLayoutEntry]> {
        let Self::MonitorLayout { entries, .. } = self else {
            return None;
        };
        Some(entries)
    }

    pub fn monitor_layout_error(&mut self, error: impl Into<String>) {
        if let Self::MonitorLayout { message, .. } = self {
            *message = error.into();
        }
    }

    pub fn push_char(&mut self, ch: char) {
        match self {
            Self::ListPanel {
                kind: ListKind::Appearance { .. },
                query,
                query_history,
                prompt: None,
                ..
            }
            | Self::Launcher {
                query,
                query_history,
                ..
            }
            | Self::Info {
                query,
                query_history,
                ..
            } => {
                if !query_history.push(query, ch) {
                    return;
                }
            }
            Self::ListPanel {
                kind: kind @ (ListKind::Wallpaper { .. } | ListKind::Music | ListKind::Video),
                query,
                query_history,
                prompt: None,
                rows,
                selected,
                list_scroll,
                source_rows,
                ..
            } => {
                // The caret may be in the middle, or typing may replace a
                // selection. The old byte length need not be a boundary in
                // the edited string. Compare the actual normalized queries.
                let previous = lowercase_key(query);
                if !query_history.push(query, ch) {
                    return;
                }
                // A new accent can change the previous letter. Lowercasing
                // Greek can change an earlier sigma too. Rebuild from the
                // full catalog if the normalized prefix changed.
                let normalized = lowercase_key(query);
                if let Some(source) = source_rows.as_deref()
                    && normalized.starts_with(&previous)
                {
                    *list_scroll = None;
                    if !ch.is_whitespace()
                        && let Some(word) = normalized.split_whitespace().next_back()
                    {
                        use crate::backend::api::WallpaperScope;
                        // The unfiltered picker omits sky destinations. Add
                        // only those rows on the first letter, retaining all
                        // existing image path buffers as the search narrows.
                        if matches!(
                            kind,
                            ListKind::Wallpaper {
                                scope: WallpaperScope::All | WallpaperScope::Scenes,
                                ..
                            }
                        ) && previous.trim().is_empty()
                        {
                            use crate::backend::compositor_common::sky_catalog;
                            rows.extend(
                                source
                                    .iter()
                                    .filter(|row| row.key.starts_with(sky_catalog::PREFIX))
                                    .cloned(),
                            );
                        }
                        filter_library_rows(rows, selected, None, [word], *kind);
                        self.select_exact_sky_destination();
                    }
                    return;
                }
            }
            Self::ListPanel {
                prompt: Some(prompt),
                message,
                ..
            } => {
                if let Some(typed) = prompt.secret() {
                    push_secret(typed, ch);
                    message.clear();
                }
                return;
            }
            Self::Locked {
                password, message, ..
            } => {
                push_secret(password, ch);
                message.clear();
            }
            Self::Inactive
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::MonitorLayout { .. }
            | Self::ControlCenter { .. }
            | Self::ListPanel { .. }
            | Self::Calendar { .. }
            | Self::SessionMenu { .. } => return,
        }
        self.refresh_search_after_edit();
    }

    pub fn backspace(&mut self) {
        match self {
            Self::ListPanel {
                kind: ListKind::Appearance { .. },
                query,
                query_history,
                prompt: None,
                ..
            }
            | Self::Launcher {
                query,
                query_history,
                ..
            }
            | Self::Info {
                query,
                query_history,
                ..
            }
            | Self::ListPanel {
                kind: ListKind::Wallpaper { .. } | ListKind::Music | ListKind::Video,
                query,
                query_history,
                prompt: None,
                ..
            } => {
                if !query_history.backspace(query) {
                    return;
                }
            }
            Self::ListPanel {
                prompt: Some(prompt),
                message,
                ..
            } => {
                if let Some(typed) = prompt.secret() {
                    pop_secret(typed);
                    message.clear();
                }
                return;
            }
            Self::Locked {
                password, message, ..
            } => {
                pop_secret(password);
                message.clear();
            }
            Self::Inactive
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::MonitorLayout { .. }
            | Self::ControlCenter { .. }
            | Self::ListPanel { .. }
            | Self::Calendar { .. }
            | Self::SessionMenu { .. } => return,
        }
        self.refresh_search_after_edit();
    }

    // User edits prioritize an exact sky ID. Background catalog refreshes
    // call refresh_matches directly to preserve the user's manual choice.
    fn refresh_search_after_edit(&mut self) {
        self.refresh_matches();
        self.select_exact_sky_destination();
    }

    /// Fit result lists in logical pixels, before publishing text, icons
    /// and hit targets. Reserve the separator and status or confirmation
    /// line separately so that they never become selectable rows.
    pub(crate) fn fit_search_lists(&mut self, [width, height]: [f32; 2]) {
        use crate::backend::compositor_common::system_ui_panel as panel;
        use crate::backend::compositor_font as font;

        let question = match self {
            Self::ListPanel {
                prompt:
                    Some(PromptKind::ClearClipboard {
                        scope,
                        count,
                        pinned,
                    }),
                ..
            } => Some(clipboard_clear_question(*scope, *count, *pinned)),
            _ => None,
        };
        let (limit, scroll, total, maximum, status) = match self {
            Self::Launcher {
                row_limit,
                list_scroll,
                matches,
                ..
            } => (row_limit, list_scroll, matches.len(), LAUNCHER_ROWS, false),
            Self::ListPanel {
                kind: kind @ (ListKind::Clipboard | ListKind::Music | ListKind::Video),
                row_limit,
                list_scroll,
                rows,
                message,
                prompt,
                ..
            } => (
                row_limit,
                list_scroll,
                rows.len(),
                kind.window(),
                prompt.is_some() || !message.is_empty(),
            ),
            _ => return,
        };
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = font::ui_font_pixel_size(description);
        let capacity = panel::ListBands::search_capacity(
            height,
            size,
            font::ui_line_height(description, size),
        );
        let available = capacity.saturating_sub(if status { 2 } else { 0 });
        if let Some(question) = question {
            // Reserve half the row for copy metadata and avoid shortening
            // the scope of a destructive action. A zero-row viewport shows
            // the full question on a separate card without moving the list.
            let column =
                panel::max_content_width(width).saturating_sub(panel::ROW_ICON_SLOT as u32);
            let fits = font::measure_ui_text_width(&question, description, size) <= column / 2;
            *limit = Some(if fits { available.min(maximum) } else { 0 });
            return;
        }
        let next = available.clamp(1, maximum);
        if limit.replace(next) != Some(next)
            && let Some(anchor) = scroll
        {
            // Keep the first scrolled item when possible. Clamping the
            // stored position too prevents a stale jump after a second resize.
            *anchor = anchor.clamp(0., total.saturating_sub(next) as f64);
        }
    }

    /// The same window drives page movement, pointer targets, shortcuts,
    /// the scrollbar, and the renderer's optional fractional guard line.
    fn rows_per_page(&self) -> usize {
        match self {
            Self::Launcher { row_limit, .. } => row_limit.unwrap_or(LAUNCHER_ROWS),
            Self::ListPanel {
                kind, row_limit, ..
            } => row_limit.unwrap_or_else(|| kind.window()),
            Self::Info { visible_rows, .. } => *visible_rows,
            _ => 0,
        }
    }

    /// Keep rows and trailing labels aligned when a confirmation temporarily
    /// disables pointer scrolling and the viewport follows the selection.
    fn rendered_panel_slice(&self) -> ListSlice {
        self.pointer_list_slice().unwrap_or_else(|| {
            let Self::ListPanel { selected, rows, .. } = self else {
                unreachable!("only list panels have a modal viewport");
            };
            let window = self.rows_per_page();
            ListSlice::new(
                None,
                selected.saturating_sub(window.saturating_sub(1)),
                rows.len(),
                window,
            )
        })
    }

    fn pointer_list_slice(&self) -> Option<ListSlice> {
        let window = self.rows_per_page();
        match self {
            Self::Launcher {
                list_scroll,
                matches,
                selected,
                inline: None,
                ..
            } => Some(ListSlice::new(
                *list_scroll,
                (*selected)
                    .min(matches.len())
                    .saturating_sub(window.saturating_sub(1)),
                matches.len(),
                window,
            )),
            Self::Info {
                list_scroll,
                matches,
                offset,
                ..
            } => Some(ListSlice::new(*list_scroll, *offset, matches.len(), window)),
            Self::ListPanel {
                list_scroll,
                kind,
                rows,
                selected,
                prompt: None,
                ..
            } => {
                let strip = usize::from(self.selected_action_strip().is_some());
                let position = if matches!(kind, ListKind::SwitcherCards { .. }) {
                    list_scroll.map(f64::round)
                } else {
                    *list_scroll
                };
                let mut first = selected.saturating_sub(window.saturating_sub(1));
                if position.is_none()
                    && matches!(
                        kind,
                        ListKind::Wallpaper {
                            scope: crate::backend::api::WallpaperScope::All,
                            ..
                        }
                    )
                    && let Some(row) = rows.get(*selected)
                    && !crate::jwm::features::wallpaper::is_control_choice(&row.key)
                {
                    // Open on the library itself. Leave settings-only pages
                    // and the pointer's scroll anchor alone.
                    first += rows[first..*selected]
                        .iter()
                        .take_while(|row| {
                            crate::jwm::features::wallpaper::is_control_choice(&row.key)
                        })
                        .count();
                }
                Some(ListSlice::new(
                    position,
                    first,
                    rows.len() + strip,
                    window + strip,
                ))
            }
            _ => None,
        }
    }

    fn list_viewport_anchor(&self) -> Option<ListViewportAnchor> {
        let Self::ListPanel {
            list_scroll: Some(_),
            rows,
            selected,
            ..
        } = self
        else {
            return None;
        };
        let slice = self.pointer_list_slice()?;
        let strip = self.notification_strip_visible_row() == Some(0);
        let index = if strip {
            Some(*selected)
        } else {
            self.visible_row_target(0)
        };
        Some(ListViewportAnchor {
            key: index
                .and_then(|index| rows.get(index))
                .map(|row| row.key.clone()),
            strip,
            position: slice.position,
        })
    }

    fn restore_list_viewport_anchor(&mut self, anchor: Option<ListViewportAnchor>) {
        let Some(anchor) = anchor else {
            return;
        };
        let Some(slice) = self.pointer_list_slice() else {
            return;
        };
        let strip = self.selected_action_strip().is_some();
        let Self::ListPanel {
            rows,
            selected,
            list_scroll,
            ..
        } = self
        else {
            return;
        };
        let position = anchor
            .key
            .as_ref()
            .and_then(|key| rows.iter().position(|row| &row.key == key))
            .map(|index| {
                let virtual_row = index
                    + usize::from(
                        strip && (index > *selected || (index == *selected && anchor.strip)),
                    );
                virtual_row as f64 + anchor.position.fract()
            })
            .unwrap_or(anchor.position);
        *list_scroll = Some(position.clamp(0.0, slice.total.saturating_sub(slice.visible) as f64));
    }

    /// Move the viewport without changing the keyboard selection or its action.
    /// None denotes a panel whose scrolling has a different meaning.
    pub fn scroll_list(&mut self, delta_rows: f64) -> Option<bool> {
        let slice = self.pointer_list_slice()?;
        if !delta_rows.is_finite() || slice.visible == 0 {
            return Some(false);
        }
        let next = (slice.position + delta_rows)
            .clamp(0.0, slice.total.saturating_sub(slice.visible) as f64);
        // An edge tick must not detach a keyboard-following viewport.
        if (next - slice.position).abs() <= f64::EPSILON {
            return Some(false);
        }
        match self {
            Self::Launcher { list_scroll, .. }
            | Self::Info { list_scroll, .. }
            | Self::ListPanel { list_scroll, .. } => *list_scroll = Some(next),
            _ => unreachable!("only list panels have a pointer list slice"),
        }
        Some(true)
    }

    pub fn pointer_scroll_fraction(&self) -> f32 {
        self.pointer_list_slice()
            .map_or(0.0, |slice| slice.fraction)
    }

    pub fn list_viewport(&self) -> Option<crate::backend::api::SystemUiListViewport> {
        let slice = self.pointer_list_slice()?;
        (slice.visible > 0).then_some(crate::backend::api::SystemUiListViewport {
            rows: slice.rendered,
            visible_rows: slice.visible,
            fraction: slice.fraction,
        })
    }

    pub(super) fn resume_keyboard_viewport(&mut self) {
        match self {
            Self::Info {
                list_scroll,
                offset,
                ..
            } => {
                if let Some(position) = list_scroll.take() {
                    *offset = position.floor().max(0.0) as usize;
                }
            }
            Self::Launcher { list_scroll, .. } | Self::ListPanel { list_scroll, .. } => {
                *list_scroll = None
            }
            _ => {}
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.is_prompting_wifi_passphrase() {
            return;
        }
        self.resume_keyboard_viewport();
        if let Self::Launcher {
            matches, selected, ..
        } = self
        {
            if matches.is_empty() {
                *selected = 0;
                return;
            }
            *selected = if *selected >= matches.len() {
                if delta < 0 { matches.len() - 1 } else { 0 }
            } else {
                (*selected as isize + delta).rem_euclid(matches.len() as isize) as usize
            };
        } else if let Self::Info {
            matches,
            offset,
            visible_rows,
            ..
        } = self
        {
            let max = matches.len().saturating_sub(*visible_rows);
            *offset = (*offset as isize + delta).clamp(0, max as isize) as usize;
        } else if let Self::ControlCenter {
            entries,
            selected,
            armed,
            ..
        } = self
        {
            // Moving off an armed row cancels the confirmation: it belonged to
            // the row the user was looking at.
            *armed = false;
            if entries.is_empty() {
                *selected = 0;
                return;
            }
            *selected = (*selected as isize + delta).rem_euclid(entries.len() as isize) as usize;
        } else if let Self::ListPanel { rows, selected, .. } = self {
            // Moving off an armed row cancels the forget confirmation: it
            // belonged to the row the user was looking at.
            disarm_list_rows(rows);
            if rows.is_empty() {
                *selected = 0;
                return;
            }
            *selected = if *selected >= rows.len() {
                if delta < 0 { rows.len() - 1 } else { 0 }
            } else {
                (*selected as isize + delta).rem_euclid(rows.len() as isize) as usize
            };
        } else if let Self::SessionMenu {
            entries,
            selected,
            armed,
        } = self
        {
            // Moving off an armed row cancels it: the confirmation belongs to
            // the row the user was looking at.
            *armed = false;
            if entries.is_empty() {
                *selected = 0;
                return;
            }
            *selected = (*selected as isize + delta).rem_euclid(entries.len() as isize) as usize;
        }
    }

    /// Resolve an `items` index to the underlying interactive row. `None`
    /// means an empty-state line, section heading, status message, or
    /// notification action strip. The strip is not a row, but the pointer
    /// can reach its chips: [`Self::notification_strip_visible_row`] keeps
    /// that mapping.
    pub fn visible_row_target(&self, visual_row: usize) -> Option<usize> {
        match self {
            Self::Launcher {
                matches, inline, ..
            } => {
                if let Some(response) = inline {
                    return (visual_row == 0 && response.actionable()).then_some(0);
                }
                if matches.is_empty() {
                    return None;
                }
                let slice = self.pointer_list_slice()?;
                let target = slice.first.checked_add(visual_row)?;
                (visual_row < slice.rendered && target < matches.len()).then_some(target)
            }
            Self::ControlCenter {
                entries,
                selected,
                shell_hub,
                visible_lines,
                ..
            } => {
                if *shell_hub {
                    shell_hub_entry_at_visible_row(entries, *selected, visual_row, *visible_lines)
                } else {
                    (visual_row < entries.len()).then_some(visual_row)
                }
            }
            Self::ListPanel {
                kind,
                rows,
                selected,
                prompt,
                ..
            } => {
                if prompt.is_some() || rows.is_empty() {
                    return None;
                }
                let slice = self.pointer_list_slice()?;
                if visual_row >= slice.rendered {
                    return None;
                }
                let virtual_row = slice.first.checked_add(visual_row)?;
                let has_action_strip = kind.notifications()
                    && !kind.notice_cards()
                    && matches!(
                        rows.get(*selected).map(|row| &row.data),
                        Some(RowData::Notification { actions, .. }) if !actions.is_empty()
                    );
                let list_row = if has_action_strip {
                    if virtual_row == selected + 1 {
                        return None;
                    }
                    virtual_row - usize::from(virtual_row > selected + 1)
                } else {
                    virtual_row
                };
                if list_row >= rows.len() {
                    return None;
                }
                Some(list_row)
            }
            Self::SessionMenu { entries, .. } => (visual_row < entries.len()).then_some(visual_row),
            Self::Inactive
            | Self::Info { .. }
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::MonitorLayout { .. }
            | Self::Locked { .. }
            | Self::Calendar { .. } => None,
        }
    }

    /// The visible row the selected notification's action strip is drawn at —
    /// the line right under its row — when the panel draws one. This is the
    /// strip's own mapping; [`Self::visible_row_target`] keeps answering for
    /// the real rows, and keeps returning `None` here, so a scroll or a
    /// press the chips did not claim falls through to the list unchanged.
    #[must_use]
    pub fn notification_strip_visible_row(&self) -> Option<usize> {
        let Self::ListPanel {
            kind,
            rows,
            selected,
            prompt,
            ..
        } = self
        else {
            return None;
        };
        if !kind.notifications() || kind.notice_cards() || prompt.is_some() || rows.is_empty() {
            return None;
        }
        if !matches!(
            rows.get(*selected).map(|row| &row.data),
            Some(RowData::Notification { actions, .. }) if !actions.is_empty()
        ) {
            return None;
        }
        let slice = self.pointer_list_slice()?;
        (*selected + 1)
            .checked_sub(slice.first)
            .filter(|row| *row < slice.rendered)
    }

    /// The chip a pointer at `text_x` hits on the action strip drawn at
    /// `visual_row`: the notification's identifier, the action's key, and
    /// the chip's index. `None` when no strip is drawn at `visual_row` —
    /// every other row keeps its ordinary meaning — or when the position
    /// lands on the gutter or a gap, where the press keeps its fallback
    /// rather than firing a neighbor it missed.
    #[must_use]
    pub fn notification_strip_chip_at_visible_row(
        &self,
        visual_row: usize,
        text_x: f32,
        font_description: &str,
        pixel_size: f32,
    ) -> Option<(u32, String, usize)> {
        if self.notification_strip_visible_row() != Some(visual_row) {
            return None;
        }
        let RowData::Notification {
            id,
            actions,
            cursor,
            ..
        } = &self.selected_notification_row()?.data
        else {
            return None;
        };
        let parts = crate::jwm::features::notifications::action_strip_parts(actions, *cursor);
        let chip = notification_chip_at_x(&parts, text_x, font_description, pixel_size)?;
        Some((*id, actions.get(chip)?.key.clone(), chip))
    }

    /// Select a row by its index in the currently rendered `items` slice.
    /// `Some(changed)` means the row is interactive.
    pub fn select_visible_row(&mut self, visual_row: usize) -> Option<bool> {
        let target = self.visible_row_target(visual_row)?;
        // A list panel's armed forget belongs to the row it was armed on, so
        // pointer-selecting another row cancels it like an arrow key does.
        if let Self::ListPanel { rows, selected, .. } = self {
            let changed = *selected != target;
            if changed {
                *selected = target;
                disarm_list_rows(rows);
            }
            return Some(changed);
        }
        let (selected, armed) = match self {
            Self::Launcher { selected, .. } => (selected, None),
            Self::ControlCenter {
                selected, armed, ..
            }
            | Self::SessionMenu {
                selected, armed, ..
            } => (selected, Some(armed)),
            _ => return None,
        };
        let changed = *selected != target;
        if changed {
            *selected = target;
            if let Some(armed) = armed {
                *armed = false;
            }
        }
        Some(changed)
    }

    /// Jump to the first or last selectable row. Returns false for panels
    /// whose arrows mean something else (calendar) or which do not carry a
    /// selection.
    pub fn jump_selection(&mut self, to_end: bool) -> bool {
        if self.is_prompting_wifi_passphrase() {
            return false;
        }
        self.resume_keyboard_viewport();
        let edge = |len: usize| if to_end { len.saturating_sub(1) } else { 0 };
        match self {
            Self::Launcher {
                matches, selected, ..
            } => *selected = edge(matches.len()),
            Self::Info {
                matches,
                offset,
                visible_rows,
                ..
            } => {
                *offset = if to_end {
                    matches.len().saturating_sub(*visible_rows)
                } else {
                    0
                }
            }
            Self::ControlCenter {
                entries,
                selected,
                armed,
                ..
            } => {
                *armed = false;
                *selected = edge(entries.len());
            }
            Self::ListPanel { rows, selected, .. } => {
                disarm_list_rows(rows);
                *selected = edge(rows.len());
            }
            Self::SessionMenu {
                entries,
                selected,
                armed,
            } => {
                *armed = false;
                *selected = edge(entries.len());
            }
            Self::MonitorLayout {
                entries,
                selected,
                reference,
                message,
            } => {
                if entries.is_empty() {
                    return false;
                }
                let previous = *selected;
                let next = edge(entries.len());
                if next == previous {
                    return false;
                }
                *selected = next;
                if *reference == *selected {
                    *reference = previous;
                }
                message.clear();
            }
            Self::Inactive
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::Locked { .. }
            | Self::Calendar { .. } => return false,
        }
        true
    }

    /// Jump the selection to a fraction `t` of the list (`0` = first, `1` =
    /// last). Used by a click on the compositor-drawn scroll track. Returns
    /// whether the selection moved.
    pub fn seek_scroll(&mut self, t: f32) -> bool {
        // The scrollbar must not move the subject underneath a modal
        // question. Keyboard and wheel navigation obey the same boundary.
        if self.is_prompting() || !t.is_finite() {
            return false;
        }
        self.resume_keyboard_viewport();
        let t = t.clamp(0.0, 1.0);
        let pick = |len: usize| {
            if len == 0 {
                0
            } else {
                ((t * (len - 1) as f32).round() as usize).min(len - 1)
            }
        };
        match self {
            Self::Launcher {
                matches, selected, ..
            } => {
                if matches.is_empty() {
                    return false;
                }
                let next = pick(matches.len());
                let changed = *selected != next;
                *selected = next;
                changed
            }
            Self::Info {
                matches,
                offset,
                visible_rows,
                ..
            } => {
                let max = matches.len().saturating_sub(*visible_rows);
                let next = pick(max.saturating_add(1));
                let changed = *offset != next;
                *offset = next.min(max);
                changed
            }
            Self::ControlCenter {
                entries,
                selected,
                armed,
                ..
            } => {
                if entries.is_empty() {
                    return false;
                }
                *armed = false;
                let next = pick(entries.len());
                let changed = *selected != next;
                *selected = next;
                changed
            }
            Self::ListPanel { rows, selected, .. } => {
                if rows.is_empty() {
                    return false;
                }
                disarm_list_rows(rows);
                let next = pick(rows.len());
                let changed = *selected != next;
                *selected = next;
                changed
            }
            Self::SessionMenu {
                entries,
                selected,
                armed,
            } => {
                if entries.is_empty() {
                    return false;
                }
                *armed = false;
                let next = pick(entries.len());
                let changed = *selected != next;
                *selected = next;
                changed
            }
            Self::MonitorLayout {
                entries,
                selected,
                reference,
                message,
            } => {
                if entries.is_empty() {
                    return false;
                }
                let next = pick(entries.len());
                if next == *selected {
                    return false;
                }
                let previous = *selected;
                *selected = next;
                if *reference == *selected {
                    *reference = previous;
                }
                message.clear();
                true
            }
            Self::Inactive
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::Locked { .. }
            | Self::Calendar { .. } => false,
        }
    }

    /// Move by one visible page without wrapping at the ends. Arrow navigation
    /// intentionally wraps for fast repeated use; Page Up/Down should instead
    /// make the first and last rows reliably reachable.
    pub fn page_selection(&mut self, direction: isize) -> bool {
        if self.is_prompting_wifi_passphrase() {
            return false;
        }
        self.resume_keyboard_viewport();
        fn stepped(index: usize, len: usize, rows: usize, direction: isize) -> usize {
            if direction < 0 {
                index.saturating_sub(rows)
            } else {
                index.saturating_add(rows).min(len.saturating_sub(1))
            }
        }

        let window = self.rows_per_page();
        match self {
            Self::Launcher {
                matches, selected, ..
            } => {
                *selected = stepped(
                    (*selected).min(matches.len()),
                    matches.len(),
                    window,
                    direction,
                )
            }
            Self::Info {
                matches,
                offset,
                visible_rows,
                ..
            } => {
                let max = matches.len().saturating_sub(*visible_rows);
                *offset = if direction < 0 {
                    offset.saturating_sub(*visible_rows)
                } else {
                    offset.saturating_add(*visible_rows).min(max)
                };
            }
            Self::ControlCenter {
                entries,
                selected,
                armed,
                shell_hub,
                visible_lines,
                ..
            } => {
                *armed = false;
                let rows = if *shell_hub {
                    (*visible_lines / 2).max(1)
                } else {
                    entries.len().max(1)
                };
                *selected = stepped(*selected, entries.len(), rows, direction);
            }
            Self::ListPanel { rows, selected, .. } => {
                disarm_list_rows(rows);
                *selected = stepped(*selected, rows.len(), window, direction);
            }
            Self::SessionMenu {
                entries,
                selected,
                armed,
            } => {
                *armed = false;
                *selected = stepped(*selected, entries.len(), entries.len().max(1), direction);
            }
            Self::MonitorLayout {
                entries,
                selected,
                reference,
                message,
            } => {
                if entries.len() < 2 {
                    return false;
                }
                let previous = *selected;
                let next = stepped(*selected, entries.len(), 1, direction);
                if next == previous {
                    return false;
                }
                *selected = next;
                if *reference == *selected {
                    *reference = previous;
                }
                message.clear();
            }
            Self::Inactive
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::Locked { .. }
            | Self::Calendar { .. } => return false,
        }
        true
    }

    /// What the highlighted row would launch, or `None` when it is a window.
    ///
    /// A window row must never produce a launch: spawning a second browser
    /// and promoting it in the frecency store is exactly what focusing the
    /// first one exists to avoid.
    pub fn selected_launch(&self) -> Option<LaunchChoice> {
        let Self::Launcher {
            entries,
            matches,
            selected,
            ..
        } = self
        else {
            return None;
        };
        let LauncherRow::App(index) = *matches.get(*selected)? else {
            return None;
        };
        entries.get(index).map(|entry| LaunchChoice {
            id: entry.name.clone(),
            command: entry.command.clone(),
            terminal: entry.terminal,
        })
    }

    pub fn set_agent_sessions(&mut self, snapshot: &serde_json::Value) {
        // Snapshot rows can move or be replaced in place. Only a selected
        // session needs an identity from the old provider.
        let previous = self
            .selected_agent_session()
            .map(|row| row.session_id.clone());
        let Self::Launcher {
            sessions,
            query,
            inline,
            restore_targets: None,
            ..
        } = self
        else {
            return;
        };
        if !super::launcher::AgentEntry::update_snapshot(sessions, snapshot) {
            return;
        }
        // A session update must not reset an unrelated pointer viewport,
        // recheck a command path, or rerank an empty query's catalog.
        if inline.is_none()
            && !query.trim().is_empty()
            && matches!(
                super::launcher::parse_query(query),
                QueryMode::Search(_) | QueryMode::Sessions(_)
            )
        {
            self.refresh_launcher_matches(RefreshSource::Sessions(previous.as_deref()));
        }
    }

    pub(crate) fn show_agent_sessions(&mut self) {
        if let Self::Launcher {
            query,
            query_history,
            restore_targets: None,
            ..
        } = self
        {
            *query_history = Default::default();
            query.clear();
            query.push_str("sessions:");
            self.refresh_matches();
        }
    }

    pub fn selected_agent_session(&self) -> Option<&super::launcher::AgentEntry> {
        let Self::Launcher {
            sessions,
            matches,
            selected,
            ..
        } = self
        else {
            return None;
        };
        match matches.get(*selected)? {
            LauncherRow::Session(index) => sessions.get(*index),
            _ => None,
        }
    }

    pub fn selected_split_layout(&self) -> Option<super::launcher::SplitLayoutAction> {
        let Self::Launcher {
            matches,
            selected,
            restore_targets: None,
            inline: None,
            ..
        } = self
        else {
            return None;
        };
        match matches.get(*selected)? {
            LauncherRow::SplitLayout(action) => Some(*action),
            _ => None,
        }
    }

    pub fn selected_scene(&self) -> Option<&super::workscenes::Workscene> {
        let Self::Launcher {
            scenes,
            matches,
            selected,
            ..
        } = self
        else {
            return None;
        };
        match matches.get(*selected)? {
            LauncherRow::Scene(index) => scenes.get(*index),
            _ => None,
        }
    }

    pub fn is_workscene_preview(&self) -> bool {
        self.is_list(ListKind::Workscene)
    }
    pub fn selected_workscene_action(&self) -> Option<&str> {
        Some(self.selected_row(ListKind::Workscene)?.key.as_str())
    }

    /// The same route used by Shell Hub buttons; never launches a helper process.
    pub fn selected_setting(&self) -> Option<super::shell_hub::ShellHubRoute> {
        let Self::Launcher {
            matches, selected, ..
        } = self
        else {
            return None;
        };
        match matches.get(*selected)? {
            LauncherRow::Setting(route) => Some(*route),
            _ => None,
        }
    }

    /// The window the highlighted row would focus, if it is a window row.
    pub fn selected_window(&self) -> Option<u64> {
        self.selected_window_entry().map(|entry| entry.id)
    }

    pub(crate) fn selected_window_entry(&self) -> Option<&WindowEntry> {
        let Self::Launcher {
            windows,
            matches,
            selected,
            ..
        } = self
        else {
            return None;
        };
        let LauncherRow::Window(index) = *matches.get(*selected)? else {
            return None;
        };
        windows.get(index)
    }

    /// The exact text copied when the current calculation is confirmed.
    pub fn computed_result(&self) -> Option<&str> {
        match self {
            Self::Launcher {
                inline: Some(LauncherInline::Calculation { result, .. }),
                ..
            } => Some(result),
            _ => None,
        }
    }

    pub(crate) fn launcher_command(&self) -> Option<&[String]> {
        match self {
            Self::Launcher {
                inline: Some(LauncherInline::Command(argv)),
                ..
            } => Some(argv),
            _ => None,
        }
    }

    /// Remember a launch, so the next time this panel opens it is nearer the
    /// top. Writing here rather than on close keeps the ranking even if the
    /// session ends abruptly.
    pub fn note_launch(&mut self, id: &str) {
        if let Self::Launcher { usage, .. } = self {
            let now = crate::jwm::features::launcher::now_seconds();
            usage.record(id, now);
            usage.save(now);
        }
    }

    pub fn take_password(&mut self) -> Option<String> {
        let Self::Locked {
            password, message, ..
        } = self
        else {
            return None;
        };
        message.clear();
        Some(std::mem::take(password))
    }

    /// Clear the lock-screen secret in place, including an authentication
    /// error. Returns false outside the lock screen.
    ///
    /// The footer advertises `Esc  clear`; overwriting before truncating keeps
    /// that action from leaving the old password bytes in the allocation.
    pub fn clear_lock_password(&mut self) -> bool {
        let Self::Locked {
            password, message, ..
        } = self
        else {
            return false;
        };
        wipe_secret(password);
        message.clear();
        true
    }

    /// Whether the lock card is idle: nothing typed and no PAM worker
    /// holding a password. Escape on a monitor's unlock prompt asks this to
    /// tell "clear what I typed" from "back out of this prompt" — backing
    /// out of a half-typed field would say how much was typed, and backing
    /// out from under a running worker would drop the answer it is about to
    /// bring back.
    pub fn lock_is_idle(&self) -> bool {
        matches!(
            self,
            Self::Locked { password, auth, .. } if password.is_empty() && !auth.is_verifying()
        )
    }

    pub fn authentication_failed(&mut self) {
        if let Self::Locked {
            password, message, ..
        } = self
        {
            wipe_secret(password);
            *message = "Authentication failed".into();
        }
    }

    /// The PAM worker has the field's contents now: say so on the status
    /// row. Typing from here collects the *next* attempt and clears this
    /// row exactly like it clears an error.
    pub fn authentication_started(&mut self) {
        if let Self::Locked { message, .. } = self {
            *message = "Verifying\u{2026}".into();
        }
    }

    /// The worker never ran — the OS refused it a thread — so the progress
    /// row would be a lie. Clear it without touching whatever the user has
    /// typed since; Enter may be tried again.
    pub fn authentication_aborted(&mut self) {
        if let Self::Locked { message, .. } = self {
            message.clear();
        }
    }

    /// Enter on the lock screen: take the field for the PAM worker and
    /// announce the wait on the status row. `None` — Enter is dead — while
    /// an attempt is already in flight: the lock screen authenticates one
    /// password at a time. Also `None` outside the lock screen.
    pub fn begin_authentication(&mut self) -> Option<String> {
        let Self::Locked { auth, .. } = self else {
            return None;
        };
        if auth.is_verifying() {
            return None;
        }
        let password = self.take_password()?;
        self.authentication_started();
        Some(password)
    }

    /// Install the worker started with the password from
    /// [`Self::begin_authentication`]. The two are split because attaching
    /// the event loop's completion notifier happens on the `Jwm` between
    /// them; a second Enter cannot interleave on the one input thread.
    pub fn track_authentication(&mut self, job: BackgroundJob<bool>) {
        if let Self::Locked { auth, .. } = self {
            auth.submit(job);
        }
    }

    /// One frame-tick look at the PAM worker; see [`AuthAttempt::poll`].
    /// Always [`AuthPoll::Pending`] outside the lock screen — a dismissed
    /// lock dropped its attempt with the rest of the state.
    pub fn poll_authentication(&mut self) -> AuthPoll {
        let Self::Locked { auth, .. } = self else {
            return AuthPoll::Pending;
        };
        auth.poll()
    }

    /// Whether the in-flight authentication's completion signal can still
    /// reach the event loop, for the notifier-hub health check; always
    /// covered outside the lock screen.
    pub fn auth_readiness_is_covered(&self) -> bool {
        let Self::Locked { auth, .. } = self else {
            return true;
        };
        auth.readiness_is_covered()
    }

    /// Refresh the lock screen's clock and date rows from `now`. Returns true
    /// when either row's text changed, meaning the overlay needs a re-sync;
    /// always false outside the lock screen, so the caller's per-minute tick
    /// costs one state check once the session is unlocked again.
    pub fn refresh_lock_clock(&mut self, now: chrono::NaiveDateTime) -> bool {
        let Self::Locked { clock, date, .. } = self else {
            return false;
        };
        let new_clock = lock_clock_line(&now);
        let new_date = lock_date_line(&now);
        if *clock == new_clock && *date == new_date {
            return false;
        }
        *clock = new_clock;
        *date = new_date;
        true
    }

    /// Show or hide the lock screen's caps-lock row. Returns true only on an
    /// actual change, so callers can tell a re-sync is warranted; always false
    /// outside the lock screen.
    pub fn set_lock_caps_lock(&mut self, on: bool) -> bool {
        let Self::Locked { caps_lock, .. } = self else {
            return false;
        };
        let changed = *caps_lock != on;
        *caps_lock = on;
        changed
    }

    /// Show, refresh, or drop the lock screen's now-playing row from the
    /// media feature's last known state. Returns true only when what the row
    /// shows actually changed, so callers can tell a re-sync is warranted:
    /// the bridge re-pushes the state every few seconds, and a paused
    /// player's re-polls format to the same row. Always false outside the
    /// lock screen, where a push costs one state check.
    pub fn set_lock_now_playing(
        &mut self,
        state: Option<&crate::jwm::features::MediaState>,
    ) -> bool {
        let Self::Locked { now_playing, .. } = self else {
            return false;
        };
        let row = state.map(crate::jwm::features::media::lock_row);
        let changed = *now_playing != row;
        *now_playing = row;
        changed
    }

    /// Structured overlay content the compositor renders as a styled panel:
    /// headline, optional search field, list rows with an optional highlighted
    /// row, and a footer hint.
    ///
    /// The event handler publishes the icon band after applying font
    /// fallbacks, so it corresponds to the exact rows the backend receives.
    pub fn overlay_parts(&self) -> OverlayParts {
        self.overlay_parts_with_compact_shell_hub(false)
    }

    pub(crate) fn overlay_parts_with_compact_shell_hub(
        &self,
        compact_shell_hub: bool,
    ) -> OverlayParts {
        match self {
            Self::Inactive => OverlayParts::default(),
            // The film strip draws its own panel. Only the words come from
            // here: the headline, the selected layout's name as the caption
            // (the single `items` row), and the footer.
            Self::LayoutPicker(picker) => {
                OverlayParts {
                    title: picker.context_title(),
                    query: None,
                    items: vec![picker.selected_caption()],
                    icons: None,
                    selected: Some(0),
                    hint: picker.hint().into(),
                    scroll: None,
                }
            }
            // The grid draws its own panel. Only the words come from here:
            // the headline, the highlighted tag's name as the caption (the
            // single `items` row), and the footer.
            Self::TagsOverview(overview) => OverlayParts {
                title: overview.workspace_heading(),
                query: overview.workspace_query().map(str::to_owned),
                items: vec![overview.caption()],
                icons: None,
                selected: Some(0),
                // Spell out the shortcuts. Font Awesome's private-use arrow
                // glyphs turn into question marks on a minimal installation.
                hint: if overview.pending.is_some_and(|press| press.window.is_some()) {
                    "Drop on another workspace to move    Esc or right-click to cancel"
                } else if overview.pending.is_some() {
                    "Release to open    Esc or right-click to cancel"
                } else if overview.just_transferred() {
                    "Enter  follow window    Esc  stay here    Arrows  select another workspace"
                } else if overview.workspace_query().is_some() {
                    if overview.workspace_query().is_some_and(|q| q.trim().is_empty()) {
                        "Esc  leave search    Type a window title or app name"
                    } else if !overview.has_workspace_match() {
                        "Esc  clear search    Backspace  edit"
                    } else if overview.multiple_workspace_matches() {
                        "Tab  workspace    Ctrl+Tab  window    Ctrl+Enter  focus window    Esc  clear"
                    } else {
                        "Tab  next    Ctrl+Enter  focus window    Enter  open workspace    Esc  clear"
                    }
                } else if overview.has_keyboard_source() {
                    "Tab  occupied    Esc  close    /  search    Enter  open    Shift+Enter  move window"
                } else {
                    "Tab  occupied    Esc  close    /  search    Enter  open    Drag a window to move"
                }.into(),
                scroll: None,
            },
            // The clock and date rows lead: the time is the glanceable reason
            // to look at a locked screen at all. Status and the password row
            // follow as before; the caps-lock note sits directly under the
            // password row it applies to, as its own row — never the message
            // row — so a wrong-password error and the indicator can be on
            // screen together without either clearing the other. While a
            // player is active its now-playing row trails the card: appended
            // last, it leaves every row above in its pinned place whether or
            // not one is playing.
            Self::Locked {
                scope,
                password,
                message,
                clock,
                date,
                caps_lock,
                now_playing,
                // The auth worker is not a row: "Verifying…" travels through
                // the status message, the outcome through the same paths a
                // keystroke would take.
                ..
            } => {
                let status = if message.is_empty() {
                    "Enter password to unlock"
                } else {
                    message
                };
                let mut items = vec![
                    format!("\u{f017}  {clock}"),
                    date.clone(),
                    status.to_string(),
                    format!(
                        "\u{f084}  Password  {}",
                        "*".repeat(password.chars().count())
                    ),
                ];
                if *caps_lock {
                    items.push("\u{f11c}  Caps Lock is on".into());
                }
                if let Some(row) = now_playing {
                    items.push(row.clone());
                }
                // A monitor card says which monitor, because the rest of
                // the desktop is still on screen around it and "locked" on
                // its own would not say what.
                let (title, hint) = match scope {
                    LockScope::Session => (
                        "\u{f023}  JWM LOCKED".to_string(),
                        "Enter  unlock    Esc  clear".to_string(),
                    ),
                    LockScope::Monitor(num) => (
                        format!("\u{f023}  MONITOR {num} LOCKED"),
                        // Escape leaves the shade up and hands the keyboard
                        // back to the monitors that are not locked, so it is
                        // "back", not "cancel": nothing is unlocked by it.
                        "Enter  unlock    Esc  back".to_string(),
                    ),
                };
                OverlayParts {
                    title,
                    query: None,
                    items,
                    icons: None,
                    selected: None,
                    hint,
                    scroll: None,
                }
            }
            Self::Launcher {
                query,
                entries,
                windows,
                matches,
                selected,
                inline,
                indexing,
                restore_targets,
                sessions,
                scenes,
                controls,
                usage,
                ..
            } => {
                if let Some(response) = inline {
                    return response.parts(query);
                }
                let mode = restore_targets.is_none().then(|| super::launcher::parse_query(query));
                let (title, empty) = match mode {
                    None => ("\u{f2d0}  Restore minimized window", "  No matching minimized windows"),
                    Some(QueryMode::Windows(_)) => ("\u{f2d0}  Windows", "  No matching windows"),
                    Some(QueryMode::Sessions(_)) => ("Agent sessions", "  No matching agent sessions"),
                    Some(QueryMode::Pinned(ref words)) => ("Pinned applications", if *indexing {
                        "  Indexing applications…"
                    } else if words.is_empty() {
                        "  Right-click an app in All to pin it"
                    } else {
                        "  No matching pinned applications"
                    }),
                    Some(QueryMode::Settings(_)) => ("Settings", "  No matching settings"),
                    Some(QueryMode::Scenes(_)) => ("Work scenes", "  No matching work scenes"),
                    _ => ("\u{f135}  Applications", if *indexing { "  Indexing applications…" } else { "  No matching applications" }),
                };
                let slice = self.pointer_list_slice().expect("launcher list");
                let start = slice.first;
                // Row icons are resolved here, one visible row at a time, never
                // for the whole catalog: the resolver's cache makes a re-resolve
                // per keystroke cheap, and a row whose icon resolves to nothing
                // keeps a `None` — the text row is exactly what it was.
                let mut row_icons: Vec<Option<String>> = Vec::new();
                let items: Vec<String> = if matches.is_empty() {
                    vec![empty.into()]
                } else {
                    matches
                        .iter()
                        .skip(start)
                        .take(slice.rendered)
                        .map(|row| match row {
                            LauncherRow::SplitLayout(action) => {
                                row_icons.push(None);
                                action.label().to_owned()
                            }
                            LauncherRow::Scene(index) => {
                                row_icons.push(None);
                                format!("[Scene] {} · preview layout and recovery actions", scenes[*index].name)
                            }
                            LauncherRow::Session(index) => {
                                row_icons.push(None);
                                sessions[*index].row()
                            }
                            LauncherRow::Control(kind) => {
                                row_icons.push(None);
                                controls.iter().find(|c| c.kind == *kind).map_or_else(String::new, |c| c.row())
                            }
                            LauncherRow::Setting(route) => {
                                row_icons.push(None);
                                if *route == ShellHubRoute::Theme {
                                    "[Setting] Theme · Appearance".into()
                                } else {
                                    format!("{}  [Setting] {} · open controls", route.icon(), route.label())
                                }
                            }
                            LauncherRow::Window(index) => {
                                let entry = &windows[*index];
                                row_icons.push(
                                    crate::jwm::features::launcher::resolve_window_icon(
                                        &entry.class,
                                        &entry.instance,
                                    ),
                                );
                                crate::jwm::features::launcher::window_row(entry)
                            }
                            LauncherRow::App(index) => {
                                let entry = &entries[*index];
                                row_icons.push(
                                    entry.icon.as_deref().and_then(
                                        crate::jwm::features::launcher::resolve_row_icon,
                                    ),
                                );
                                let mut label = if entry.terminal {
                                    format!("{}  \u{f120}", entry.label())
                                } else {
                                    entry.label().to_owned()
                                };
                                if usage.pins.contains(entry.desktop_id.as_deref(), &entry.name) {
                                    label.insert_str(0, "★  ");
                                }
                                label
                            }
                        })
                        .collect()
                };
                let icons = row_icon_payload(row_icons, items.len());
                let scroll = (!matches.is_empty()).then(|| crate::backend::api::ScrollWindow {
                    first: start,
                    visible: slice.visible,
                    total: matches.len(),
                });
                OverlayParts {
                    title: title.into(),
                    query: Some(query.clone()),
                    selected: slice.selected(*selected),
                    items,
                    icons,
                    // `/` lists open windows; it cannot be arithmetic, so the
                    // two modes never compete for the same query.
                    hint: if restore_targets.is_some() {
                        "Click/Enter  restore    ↑/↓  select    Esc  cancel".into()
                    } else if !matches.is_empty() && *selected >= matches.len() {
                        "↑/↓ select a result   Ctrl+Tab scope   Esc close".into()
                    } else if matches!(mode, Some(QueryMode::Windows(_))) {
                        if self.launcher_shortcuts_enabled() {
                            "Enter or Ctrl+1–9 focus   Ctrl+Tab scope   title: app: class: instance:   tag:1,3 screen:0 is:floating".into()
                        } else {
                            self.launcher_filter_suggestions().map_or_else(
                                || r#"Try "exact phrase" or class:editor -draft   Ctrl+U clear   Ctrl+Tab scope"#.into(),
                                |suggestions| {
                                    let mut hint = suggestions.hint();
                                    if self.search_cursor().is_none() {
                                        let chars = query.chars().count();
                                        if suggestions.fits(chars, false, MAX_SHELL_QUERY_CHARS) {
                                            hint.push_str("   Tab complete first");
                                        }
                                        if suggestions.fits(chars, true, MAX_SHELL_QUERY_CHARS) {
                                            hint.push_str("   Shift+Tab complete last");
                                        }
                                    }
                                    hint
                                },
                            )
                        }
                    } else if matches!(mode, Some(QueryMode::Apps(_) | QueryMode::Pinned(_))) && matches.is_empty() {
                        "Try name:editor -beta   alias:photo   is:desktop or is:path   Ctrl+U clear".into()
                    } else if self.selected_launcher_control().is_some() {
                        "Enter or Ctrl+1–9 show in Control Center   Ctrl+Tab scope   Esc close".into()
                    } else if let Some(LauncherRow::App(index)) = matches.get(*selected)
                        && slice.selected(*selected).is_some()
                    {
                        let entry = &entries[*index];
                        let action = if usage.pins.contains(entry.desktop_id.as_deref(), &entry.name) {
                            "unpin"
                        } else {
                            "pin"
                        };
                        format!("Ctrl+P {action}   Enter or Ctrl+1–9 open   Ctrl+Tab scope   Esc close")
                    } else if self.launcher_shortcuts_enabled() {
                        "Enter or Ctrl+1–9 open   Ctrl+Tab scope   > command   Esc close".into()
                    } else {
                        "Ctrl+Tab scope   Ctrl+U clear   Esc close"
                            .into()
                    },
                    scroll,
                }
            }
            Self::Info {
                list_scroll: _,
                title,
                lines,
                scope,
                query,
                matches,
                ..
            } => {
                let slice = self.pointer_list_slice().expect("info list");
                let items: Vec<String> = if matches.is_empty() {
                    vec![self.shortcut_empty_message()]
                } else {
                    matches
                        .iter()
                        .skip(slice.first)
                        .take(slice.rendered)
                        .map(|&index| lines[index].plain_text())
                        .collect()
                };
                let scroll = (!matches.is_empty()).then(|| crate::backend::api::ScrollWindow {
                    first: slice.first,
                    visible: slice.visible,
                    total: matches.len(),
                });
                let group = scope.filter(|s| *s != crate::backend::api::ShortcutScope::All);
                let title = group.map_or(title.as_str(), |s| s.label());
                let mut hint = String::new();
                if !query.is_empty() {
                    hint.push_str("Ctrl+U clear   ");
                }
                if scope.is_some() {
                    hint.push_str("Ctrl+Tab group   ");
                }
                hint.push_str("Esc close");
                if slice.visible < matches.len() {
                    hint.push_str("   PgUp / PgDn browse");
                }
                OverlayParts {
                    title: if query.is_empty() {
                        format!("{title}  ·  {}", matches.len())
                    } else {
                        let total = group.map_or(lines.len(), |s| {
                            lines.iter().filter(|row| row.scope == s).count()
                        });
                        format!("{title}  ·  {} of {total}", matches.len())
                    },
                    query: Some(query.clone()),
                    items,
                    icons: None,
                    selected: None,
                    hint,
                    scroll,
                }
            }
            Self::ControlCenter {
                entries,
                selected,
                armed,
                shell_hub,
                visible_lines,
                ..
            } => {
                let (items, visual_selection, scroll) = if *shell_hub && entries.is_empty() {
                    (vec!["No matching controls".into()], None, None)
                } else if *shell_hub {
                    shell_hub_rows(entries, *selected, *armed, *visible_lines)
                } else {
                    (
                        entries
                            .iter()
                            .enumerate()
                            .map(|(index, entry)| {
                                let row = Self::control_row_text(entry);
                                if *armed && index == *selected {
                                    format!("{row}   \u{2190} Enter to confirm")
                                } else {
                                    row
                                }
                            })
                            .collect(),
                        Some((*selected).min(entries.len().saturating_sub(1))),
                        None,
                    )
                };
                OverlayParts {
                    title: if *shell_hub {
                        "\u{f1de}  JWM SHELL".into()
                    } else {
                        "\u{f1de}  CONTROL CENTER".into()
                    },
                    query: shell_hub.then(|| self.search_query().unwrap_or_default().to_owned()),
                    items,
                    icons: None,
                    selected: visual_selection,
                    hint: if *armed {
                        "Click/Enter  confirm    Esc  back".into()
                    } else if entries.get(*selected).is_some_and(|entry| matches!(entry.kind,
                        ControlKind::BarPosition | ControlKind::BarThickness | ControlKind::BarPadding)) {
                        if *shell_hub && compact_shell_hub {
                            "Left/Right or wheel   Enter next   Esc".into()
                        } else {
                            "\u{f060}/\u{f061} / wheel  adjust    Click/Enter  next    Saved automatically    Esc".into()
                        }
                    } else if *shell_hub && compact_shell_hub {
                        // Keep navigation visible when the panel has less logical width.
                        "Up/Down   Enter select   Esc close".into()
                    } else if *shell_hub {
                        "U music  V video  A apps  N notices  C clipboard  D calendar  W wallpaper  T theme    \u{f062}/\u{f063}  Enter  Esc"
                            .into()
                    } else {
                        "\u{f060}/\u{f061}  adjust    Click/Enter  toggle    Esc  close".into()
                    },
                    scroll,
                }
            }
            Self::ListPanel {
                kind,
                rows,
                row_icons,
                selected,
                message,
                prompt,
                query,
                empty,
                ..
            } => {
                // A password owns the card, including on a short output with
                // a long scan. The original rows stay in the picker for Esc.
                if let Some(PromptKind::Passphrase(typed)) = prompt {
                    let subject = passphrase_prompt_subject(
                        rows.get(*selected).map(|row| row.key.as_str()),
                    );
                    return OverlayParts {
                        title: format!("Join Wi-Fi  ·  {subject}"),
                        query: Some("•".repeat(typed.0.chars().count())),
                        items: if message.is_empty() { Vec::new() } else { vec![message.clone()] },
                        hint: kind.hint(prompt.as_ref()).into(),
                        ..Default::default()
                    };
                }
                if let Some(PromptKind::ClearClipboard { count, pinned, scope }) = prompt
                    && self.rows_per_page() == 0
                {
                    let mut items = vec![match scope {
                        ClipboardClearScope::Unpinned => format!("Clear {}?", count - pinned),
                        ClipboardClearScope::All => format!("Clear all {count}?"),
                    }];
                    if *pinned > 0 {
                        let action = if *scope == ClipboardClearScope::All { "Delete" } else { "Keep" };
                        let pin = if *pinned == 1 { "pin" } else { "pins" };
                        items.push(format!("{action} {pinned} {pin}"));
                    }
                    return OverlayParts {
                        title: "Clipboard".into(),
                        items,
                        hint: "Enter clear   Esc".into(),
                        ..Default::default()
                    };
                }
                // One renderer for the notification center and the three
                // pickers: a scrolling window over the rows, then the status
                // line or the masked prompt underneath.
                let action_strip = prompt.is_none().then(|| self.selected_action_strip()).flatten();
                let slice = self.rendered_panel_slice();
                let row_at = |virtual_row: usize| -> Option<usize> {
                    if action_strip.is_some() && virtual_row == selected + 1 { return None; }
                    Some(virtual_row - usize::from(action_strip.is_some() && virtual_row > selected + 1))
                };
                let scroll = (!rows.is_empty()).then(|| crate::backend::api::ScrollWindow {
                    first: slice.first,
                    visible: slice.visible,
                    total: slice.total,
                });
                let mut items: Vec<String> = if rows.is_empty() {
                    // A filter matching nothing differs from an empty source.
                    // Wallpaper scan status remains visible below that result.
                    let fallback: &str = if self.switcher_search_total().is_some() {
                        "No matching windows"
                    } else if self.is_appearance_picker() {
                        empty
                    } else if !query.is_empty() && matches!(kind,ListKind::Wallpaper {..}) {
                        "No matching wallpapers"
                    } else if !query.is_empty() && matches!(kind, ListKind::Music | ListKind::Video) {
                        "No matching media files"
                    } else if !message.is_empty() {
                        message.as_str()
                    } else if !query.trim().is_empty() && matches!(kind,ListKind::NotificationSearch(_)) {
                        "No matching notifications"
                    } else if !query.is_empty() && *kind == ListKind::Clipboard {
                        "No matching entries"
                    } else {
                        empty.as_str()
                    };
                    vec![format!("  {fallback}")]
                } else {
                    (slice.first..slice.first + slice.rendered)
                        .map(|virtual_row| {
                            let Some(index) = row_at(virtual_row) else {
                                return action_strip.clone().unwrap_or_default();
                            };
                            let row = &rows[index];
                            // The armed forget names its confirm keys on the
                            // row, the way the control center's armed rows do.
                            if row.data.forget_armed() {
                                format!(
                                    "{}   \u{2190} d / middle-click again to forget",
                                    row.text
                                )
                            } else {
                                row.text.clone()
                            }
                        })
                        .collect()
                };
                // The row icons align with the visible slice of `rows`;
                // every line appended or inserted below gets a `None` so the
                // payload keeps `icons.len() == items.len()`. Lists without
                // icons carry an empty vec, and their payload stays `None`
                // throughout.
                let mut icons: Option<Vec<Option<String>>> =
                    if row_icons.is_empty() || row_icons.len() != rows.len() {
                        None
                    } else {
                        Some(
                            (slice.first..slice.first + slice.rendered)
                                .map(|virtual_row| row_at(virtual_row)
                                    .and_then(|index| row_icons.get(index).cloned().flatten()))
                                .collect(),
                        )
                    };
                if let Some(prompt) = prompt {
                    items.push(String::new());
                    if let Some(icons) = &mut icons {
                        icons.push(None);
                    }
                    match prompt {
                        PromptKind::Passphrase(_) => unreachable!("password owns the card"),
                        PromptKind::Pin { typed, device } => {
                            items.push(format!(
                                "\u{f084}  PIN for {device}  {}",
                                "*".repeat(typed.chars().count())
                            ));
                        }
                        PromptKind::Confirm { passkey, device } => {
                            items.push(format!(
                                "\u{f293}  Confirm passkey {} on '{device}'?",
                                crate::jwm::features::pairing::format_passkey(*passkey),
                            ));
                        }
                        PromptKind::Display { code, device } => {
                            items.push(format!("\u{f293}  Enter {code} on '{device}'"));
                        }
                        PromptKind::Authorize { device, service } => {
                            // Two different questions, and the difference
                            // matters: one grants a bond, the other grants a
                            // profile to a device that already has one.
                            items.push(match service {
                                Some(service) => format!(
                                    "\u{f293}  Allow '{device}' to use {service}?"
                                ),
                                None => format!("\u{f293}  Allow '{device}' to pair?"),
                            });
                        }
                        PromptKind::ClearClipboard { count, pinned, scope } => {
                            items.push(clipboard_clear_question(*scope, *count, *pinned));
                        }
                    }
                    if let Some(icons) = &mut icons {
                        icons.push(None);
                    }
                } else if !message.is_empty()
                    && (!rows.is_empty() || self.is_appearance_picker() || (matches!(kind, ListKind::Wallpaper {..} | ListKind::Music | ListKind::Video) && !query.is_empty()))
                {
                    if !self.is_appearance_picker() {
                        items.push(String::new());
                    }
                    items.push(format!("  {message}"));
                    if let Some(icons) = &mut icons {
                        icons.resize(items.len(), None);
                    }
                }
                let icons = icons.and_then(|icons| row_icon_payload(icons, items.len()));
                // An armed forget swaps the key list for its own confirm
                // hint, the way the control center's armed rows do; a prompt
                // on screen still outranks both.
                let forget_armed =
                    prompt.is_none() && rows.iter().any(|row| row.data.forget_armed());
                OverlayParts {
                    title: if let Some(total) = self.switcher_search_total() {
                        format!("{}  ·  {} of {total}", kind.title(), rows.len())
                    } else if matches!(kind, ListKind::LiveActivities { .. }) && !rows.is_empty() {
                        format!("{}  ·  {}", kind.title(), rows.len())
                    } else if matches!(kind, ListKind::NotificationSearch(_) | ListKind::Wallpaper {..} | ListKind::Music | ListKind::Video) {
                        let position = if *selected < rows.len() { selected + 1 } else { 0 };
                        format!("{}  ·  {position}/{}", kind.title(), rows.len())
                    } else {
                        kind.title().to_string()
                    },
                    // Searchable pickers share the launcher's query bar and
                    // caret. Other kinds never collect a query.
                    query: (self.switcher_search_total().is_some() || self.is_appearance_picker() || matches!(kind, ListKind::NotificationSearch(_) | ListKind::Clipboard | ListKind::Wallpaper {..} | ListKind::Music | ListKind::Video))
                        .then(|| query.clone()),
                    selected: if prompt.is_none() { slice.selected(*selected) } else { None },
                    items,
                    icons,
                    hint: if self.switcher_search_total().is_some() {
                        if rows.is_empty() {
                            "Ctrl+U  clear · Esc  cancel".into()
                        } else {
                            "Enter  switch · Ctrl+U  clear · Esc  cancel".into()
                        }
                    } else if matches!(kind, ListKind::LiveActivities { .. }) {
                        self.activity_hint().into()
                    } else if self.is_wallpaper_picker() && rows.is_empty() {
                        "Ctrl+Tab category   Ctrl+U clear   F5 refresh   Esc close".into()
                    } else if self.is_appearance_picker() && rows.is_empty() {
                        "Ctrl+U clear   Ctrl+Tab category   Esc back".into()
                    } else if self.is_appearance_picker() && self.selected_theme().is_some() {
                        if query.is_empty() {
                            "Space preview   Enter saves   Ctrl+Tab category   Ctrl+Enter session   Esc back"
                        } else {
                            "Shift+Space preview   Enter saves   Ctrl+U clear   Ctrl+Tab category"
                        }.into()
                    } else if self.is_appearance_picker() && !query.is_empty() {
                        "Shift+Space preview   Enter choose   Ctrl+U clear   Ctrl+Tab category".into()
                    } else if forget_armed {
                        "d / middle-click  confirm forget    Esc  close".to_string()
                    } else if matches!(kind, ListKind::Music | ListKind::Video)
                        && prompt.is_none()
                        && super::media_library::playlist_exceeds_limit(rows)
                    {
                        use super::media_library::{MAX_QUEUE_FILES, MAX_REQUEST_BYTES};
                        let limit = if rows.len() > MAX_QUEUE_FILES {
                            format!("{MAX_QUEUE_FILES} files")
                        } else {
                            format!("{} KiB of paths", MAX_REQUEST_BYTES / 1024)
                        };
                        format!("Ctrl+Enter  {limit} max · Filter or press Enter for one file")
                    } else if *kind == ListKind::Clipboard && prompt.is_none() && *selected >= rows.len() {
                        // No row owns Enter, Delete or Ctrl+P until the user
                        // changes the filter or explicitly selects a copy.
                        match (rows.is_empty(), query.is_empty()) {
                            (true, true) => "Esc close",
                            (true, false) => "Ctrl+U clear filter   Ctrl+Tab next filter   Esc close",
                            (false, true) => "↑/↓ select a copy   Ctrl+Tab filter   Esc close",
                            (false, false) => "↑/↓ select a copy   Ctrl+U clear filter   Esc close",
                        }.into()
                    } else if kind.notifications() && prompt.is_none() {
                        let searching = matches!(kind,ListKind::NotificationSearch(_));
                        let selected_row = rows.get(*selected).map(|row| &row.data);
                        let mut hint = match selected_row {
                            None if searching && !rows.is_empty() => "Up/Down select a result   Esc end search   Ctrl+U clear filter",
                            None if searching => "Esc end search   Ctrl+U clear filter",
                            None => "Esc  close",
                            Some(RowData::Notification { actions, .. }) if actions.is_empty() => {
                                if searching {
                                    "Esc end search   Enter/Del dismiss   Ctrl+U clear filter"
                                } else {
                                    "Esc close   / search   d/Enter dismiss   c clear"
                                }
                            }
                            _ => kind.hint(None),
                        }.to_string();
                        if !searching
                            && let Some(RowData::Notification { sender: Some(sender), .. }) = selected_row
                        {
                            hint.push_str("  ");
                            hint.push_str(sender.hint());
                        }
                        hint
                    } else {
                        kind.hint(prompt.as_ref()).to_string()
                    },
                    scroll,
                }
            }
            Self::Calendar { view, clock, .. } => {
                let mut items = vec![clock.clone(), String::new()];
                items.extend(crate::jwm::features::calendar::month_grid(view));
                OverlayParts {
                    title: format!("\u{f073}  {}", view.title()),
                    query: None,
                    items,
                    icons: None,
                    selected: None,
                    hint: "\u{f060}/\u{f061}  month    \u{f062}/\u{f063}  year    t  today    click edge days  month    click weekday sides  year    click clock  today    Esc  close"
                        .into(),
                    scroll: None,
                }
            }
            Self::SessionMenu {
                entries,
                selected,
                armed,
            } => {
                let items = entries
                    .iter()
                    .enumerate()
                    .map(|(index, action)| {
                        crate::jwm::features::session::menu_row(
                            *action,
                            *armed && index == *selected,
                        )
                    })
                    .collect();
                let hint = if *armed {
                    "Click/Enter  confirm    Esc  cancel".to_string()
                } else {
                    "Click/Enter  select    \u{f062}/\u{f063}  move    Esc  close".to_string()
                };
                OverlayParts {
                    title: "\u{f011}  SESSION".into(),
                    query: None,
                    items,
                    icons: None,
                    selected: Some((*selected).min(entries.len().saturating_sub(1))),
                    hint,
                    scroll: None,
                }
            }
            Self::MonitorLayout {
                entries,
                selected,
                reference,
                message,
            } => {
                let text = monitor_layout_overlay(entries, *selected, *reference, message);
                let mut lines = text.lines().map(str::to_string);
                let title = lines.next().unwrap_or_default();
                let mut items: Vec<String> = lines.collect();
                if items.first().is_some_and(String::is_empty) {
                    items.remove(0);
                }
                let hint = if items.len() >= 4 {
                    let tail = items.split_off(items.len() - 4);
                    while items.last().is_some_and(String::is_empty) {
                        items.pop();
                    }
                    tail.join("\n")
                } else {
                    String::new()
                };
                OverlayParts {
                    title,
                    query: None,
                    items,
                    icons: None,
                    selected: None,
                    hint,
                    scroll: None,
                }
            }
        }
    }

    /// Flat-text form of [`Self::overlay_parts`]; the layout contract several
    /// tests (and any plain-text consumer) rely on.
    pub fn overlay_text(&self) -> String {
        if let Self::MonitorLayout {
            entries,
            selected,
            reference,
            message,
        } = self
        {
            return monitor_layout_overlay(entries, *selected, *reference, message);
        }
        let parts = self.overlay_parts();
        if !parts.title.is_empty() || !parts.items.is_empty() {
            let mut out = format!("{}\n\n", parts.title);
            if let Some(query) = &parts.query {
                let label = if self.is_prompting_wifi_passphrase() {
                    "Password"
                } else {
                    "\u{f002}"
                };
                let _ = writeln!(out, "{label}  {query}_\n");
            }
            for (row, item) in parts.items.iter().enumerate() {
                let marker = if parts.selected == Some(row) {
                    "\u{f054}"
                } else {
                    " "
                };
                let _ = writeln!(out, "{marker} {item}");
                if parts.selected == Some(row)
                    && self.notice_view().is_some_and(|v| v.capacity.is_some())
                    && let Some(ListRow {
                        data:
                            RowData::Notification {
                                actions, cursor, ..
                            },
                        ..
                    }) = self.selected_notification_row()
                    && !actions.is_empty()
                {
                    let _ = writeln!(
                        out,
                        "  {}",
                        super::notifications::action_strip(actions, *cursor)
                    );
                }
            }
            let _ = write!(out, "\n{}", parts.hint);
            out
        } else {
            String::new()
        }
    }

    fn refresh_matches(&mut self) {
        self.resume_keyboard_viewport();
        match self {
            Self::ControlCenter { .. } => self.filter_hub(),
            Self::Launcher { .. } => self.refresh_launcher_matches(RefreshSource::Edit),
            Self::ListPanel {
                kind: ListKind::Appearance { .. },
                ..
            } => self.filter_appearance(),
            Self::Info {
                query,
                lines,
                matches,
                offset,
                scope,
                ..
            } => {
                *offset = 0;
                *matches = shortcuts::search_scoped(lines, query, *scope);
            }
            Self::ListPanel {
                kind: kind @ (ListKind::Wallpaper { .. } | ListKind::Music | ListKind::Video),
                rows,
                source_rows: Some(source),
                selected,
                query,
                ..
            } => {
                let normalized = lowercase_key(query);
                filter_library_rows(
                    rows,
                    selected,
                    Some(source),
                    normalized.split_whitespace(),
                    *kind,
                );
            }
            Self::Inactive
            | Self::Locked { .. }
            | Self::LayoutPicker(_)
            | Self::TagsOverview(_)
            | Self::MonitorLayout { .. }
            | Self::ListPanel { .. }
            | Self::Calendar { .. }
            | Self::SessionMenu { .. } => {}
        }
    }
}

pub(super) fn cycle_index(index: usize, len: usize, delta: isize) -> usize {
    debug_assert!(len > 0);
    let index = index % len;
    let distance = delta.unsigned_abs() % len;
    if delta.is_negative() {
        if distance > index {
            len - (distance - index)
        } else {
            index - distance
        }
    } else if distance >= len - index {
        distance - (len - index)
    } else {
        index + distance
    }
}

fn normalize_monitor_positions(entries: &mut [MonitorLayoutEntry]) {
    let min_x = entries.iter().map(|entry| entry.x).min().unwrap_or(0);
    let min_y = entries.iter().map(|entry| entry.y).min().unwrap_or(0);
    if min_x == 0 && min_y == 0 {
        return;
    }
    for entry in entries {
        entry.x = entry.x.saturating_sub(min_x);
        entry.y = entry.y.saturating_sub(min_y);
    }
}

fn monitor_attachment(
    target: &MonitorLayoutEntry,
    anchor: &MonitorLayoutEntry,
) -> Option<MonitorDirection> {
    if target.x.saturating_add(target.width) == anchor.x {
        Some(MonitorDirection::Left)
    } else if target.x == anchor.x.saturating_add(anchor.width) {
        Some(MonitorDirection::Right)
    } else if target.y.saturating_add(target.height) == anchor.y {
        Some(MonitorDirection::Above)
    } else if target.y == anchor.y.saturating_add(anchor.height) {
        Some(MonitorDirection::Below)
    } else {
        None
    }
}

fn aligned_position(
    anchor_start: i32,
    anchor_size: i32,
    target_size: i32,
    alignment: MonitorAlignment,
) -> i32 {
    let offset = match alignment {
        MonitorAlignment::Start => 0,
        MonitorAlignment::Center => (i64::from(anchor_size) - i64::from(target_size)) / 2,
        MonitorAlignment::End => i64::from(anchor_size) - i64::from(target_size),
    };
    (i64::from(anchor_start) + offset).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn monitor_attachment_summary(
    entries: &[MonitorLayoutEntry],
    selected: usize,
    reference: usize,
) -> Option<String> {
    let target = entries.get(selected)?;
    let anchor = entries.get(reference)?;
    let attachment = monitor_attachment(target, anchor)?;
    let (side, axis, offset) = match attachment {
        MonitorDirection::Left => ("left of", "vertical", target.y.saturating_sub(anchor.y)),
        MonitorDirection::Right => ("right of", "vertical", target.y.saturating_sub(anchor.y)),
        MonitorDirection::Above => ("above", "horizontal", target.x.saturating_sub(anchor.x)),
        MonitorDirection::Below => ("below", "horizontal", target.x.saturating_sub(anchor.x)),
    };
    Some(format!(
        "{} {side} {}; {axis} offset {offset:+} px",
        target.name, anchor.name
    ))
}

fn monitor_layout_overlay(
    entries: &[MonitorLayoutEntry],
    selected: usize,
    reference: usize,
    message: &str,
) -> String {
    let mut out = String::from("\u{f108}  DISPLAY LAYOUT\n\n");
    out.push_str(&monitor_layout_preview(entries, selected, reference));
    out.push('\n');
    if let Some(summary) = monitor_attachment_summary(entries, selected, reference) {
        writeln!(out, "\nLock: {summary}").expect("writing to a String cannot fail");
    }
    for (index, entry) in entries.iter().enumerate() {
        let target = if index == selected { '>' } else { ' ' };
        let anchor = if index == reference { '*' } else { ' ' };
        writeln!(
            out,
            "{target}{anchor} {}  {}x{}  @ {},{}",
            entry.name, entry.width, entry.height, entry.x, entry.y
        )
        .expect("writing to a String cannot fail");
    }
    if !message.is_empty() {
        writeln!(out, "\n! {message}").expect("writing to a String cannot fail");
    }
    out.push_str(
        "\nTab  target    [ / ]  reference    Arrow  attach side\nHome/End / PgUp/PgDn  jump target    Shift+Arrow  10px    Ctrl+Arrow  1px\nS / C / E  align start / center / end\nEnter / middle-click  apply layout    Esc  cancel",
    );
    out
}

fn monitor_layout_preview(
    entries: &[MonitorLayoutEntry],
    selected: usize,
    reference: usize,
) -> String {
    const WIDTH: usize = 52;
    const HEIGHT: usize = 10;
    let max_x = entries
        .iter()
        .map(|entry| entry.x.saturating_add(entry.width.max(1)))
        .max()
        .unwrap_or(1)
        .max(1);
    let max_y = entries
        .iter()
        .map(|entry| entry.y.saturating_add(entry.height.max(1)))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut canvas = vec![vec![' '; WIDTH]; HEIGHT];

    // Draw the selected output last so its outline remains visible when the
    // current layout contains mirrored/overlapping outputs.
    let order = (0..entries.len())
        .filter(|&i| i != selected)
        .chain((selected < entries.len()).then_some(selected));
    for index in order {
        let entry = &entries[index];
        let x0 = scale_preview(entry.x, max_x, WIDTH);
        let y0 = scale_preview(entry.y, max_y, HEIGHT);
        let mut x1 = scale_preview(entry.x.saturating_add(entry.width), max_x, WIDTH);
        let mut y1 = scale_preview(entry.y.saturating_add(entry.height), max_y, HEIGHT);
        x1 = x1.max((x0 + 5).min(WIDTH - 1)).min(WIDTH - 1);
        y1 = y1.max((y0 + 2).min(HEIGHT - 1)).min(HEIGHT - 1);
        let horizontal = if index == selected { '=' } else { '-' };
        let vertical = if index == selected { '#' } else { '|' };
        canvas[y0][x0..=x1].fill(horizontal);
        canvas[y1][x0..=x1].fill(horizontal);
        for row in canvas.iter_mut().take(y1 + 1).skip(y0) {
            row[x0] = vertical;
            row[x1] = vertical;
        }
        for &(x, y) in &[(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
            canvas[y][x] = '+';
        }
        let marker = if index == selected {
            '>'
        } else if index == reference {
            '*'
        } else {
            char::from_digit(u32::try_from((index + 1).min(9)).unwrap_or(9), 10).unwrap_or('?')
        };
        let label = format!("{marker}{}", entry.name);
        for (offset, ch) in label.chars().take(x1.saturating_sub(x0 + 1)).enumerate() {
            canvas[(y0 + 1).min(y1)][x0 + 1 + offset] = ch;
        }
    }

    canvas
        .into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn scale_preview(value: i32, max: i32, extent: usize) -> usize {
    let extent_max = extent.saturating_sub(1);
    let value = u64::try_from(value.max(0)).unwrap_or(0);
    let max = u64::try_from(max.max(1)).unwrap_or(1);
    let extent_max_u64 = u64::try_from(extent_max).unwrap_or(u64::MAX);
    usize::try_from(value.saturating_mul(extent_max_u64) / max).unwrap_or(extent_max)
}

/// Whether opening the launcher should start a catalog refresh.
///
/// Passing `now` in keeps the policy deterministic in unit tests and avoids
/// wall-clock jumps. A timestamp from the future is treated as fresh until the
/// monotonic clock catches up.
#[must_use]
pub(crate) fn application_catalog_is_stale(refreshed_at: Option<Instant>, now: Instant) -> bool {
    refreshed_at.is_none_or(|refreshed_at| {
        now.saturating_duration_since(refreshed_at) >= APPLICATION_CATALOG_TTL
    })
}

/// Scan desktop entries and PATH without holding up compositor input or a
/// frame. The worker publishes one immutable, sorted snapshot; only the event
/// loop installs it into [`crate::jwm::features::FeatureStates`].
#[must_use]
pub(crate) fn start_application_discovery() -> BackgroundJob<Arc<[LaunchEntry]>> {
    BackgroundJob::spawn(|| Arc::<[LaunchEntry]>::from(discover_applications()))
}

fn discover_applications() -> Vec<LaunchEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = dirs::home_dir();
    let data_dirs = std::env::var_os("XDG_DATA_DIRS");
    let roots = application_data_roots(data_home.as_deref(), home.as_deref(), data_dirs.as_deref());
    let locales = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .map(|locale| desktop_locale_order(&locale))
        .unwrap_or_default();
    let mut scan_budget = ApplicationScanBudget::default();
    for root in roots {
        scan_desktop_dir(&root, &mut entries, &mut seen, &mut scan_budget, &locales);
        if entries.len() >= MAX_DISCOVERED_APPLICATIONS {
            break;
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        scan_path_applications(&path, &mut entries, &mut seen);
    }
    entries.sort_by(|left, right| left.sort_key.cmp(&right.sort_key));
    entries
}

/// Resolve the catalog's data directories without letting an empty or relative
/// XDG value make application discovery depend on the compositor's cwd.
fn application_data_roots(
    data_home: Option<&Path>,
    home: Option<&Path>,
    data_dirs: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(base) = data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share"))
        })
    {
        roots.push(base.join("applications"));
    }
    let data_dirs = data_dirs
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsStr::new("/usr/local/share:/usr/share"));
    for base in std::env::split_paths(data_dirs).filter(|path| path.is_absolute()) {
        if roots.len() >= MAX_APPLICATION_ROOTS {
            break;
        }
        let root = base.join("applications");
        // Repeated roots otherwise spend the shared scan budget rereading the
        // same files and can hide applications in later directories.
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

fn scan_path_applications(
    path: &OsStr,
    entries: &mut Vec<LaunchEntry>,
    seen: &mut HashSet<String>,
) {
    let mut examined = 0_usize;
    'path_directories: for dir in std::env::split_paths(path).take(MAX_PATH_DIRECTORIES) {
        let Ok(items) = fs::read_dir(dir) else {
            continue;
        };
        for item in items.flatten() {
            if examined >= MAX_PATH_ENTRIES || entries.len() >= MAX_DISCOVERED_APPLICATIONS {
                break 'path_directories;
            }
            examined += 1;
            let name = item.file_name().to_string_lossy().into_owned();
            if name.starts_with('.')
                || name.trim().is_empty()
                || name.chars().any(char::is_control)
                || seen.contains(&name)
            {
                continue;
            }
            let Ok(meta) = item.metadata() else { continue };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            // Claim the basename only after this candidate is known to be
            // executable. A non-executable file earlier in PATH must not
            // hide a valid program with the same name in a later entry.
            if !seen.insert(name.clone()) {
                continue;
            }
            let search = name.to_lowercase();
            entries.push(LaunchEntry::new(
                name.clone(),
                vec![name],
                // A bare executable on PATH declares nothing, so it is
                // launched as-is rather than guessed at.
                false,
                // ...and declares no icon either; the row stays text-only.
                None,
                search,
            ));
        }
    }
}

fn scan_desktop_dir(
    root: &Path,
    entries: &mut Vec<LaunchEntry>,
    seen: &mut HashSet<String>,
    budget: &mut ApplicationScanBudget,
    locales: &[String],
) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if budget.directories >= MAX_APPLICATION_DIRECTORIES
            || entries.len() >= MAX_DISCOVERED_APPLICATIONS
        {
            return;
        }
        budget.directories += 1;
        let Ok(items) = fs::read_dir(directory) else {
            continue;
        };
        for item in items.flatten() {
            if entries.len() >= MAX_DISCOVERED_APPLICATIONS
                || budget.directory_entries >= MAX_APPLICATION_DIRECTORY_ENTRIES
                || budget.desktop_files >= MAX_DESKTOP_FILES
                || budget.desktop_bytes >= MAX_DESKTOP_TOTAL_BYTES
            {
                return;
            }
            budget.directory_entries += 1;
            let Ok(file_type) = item.file_type() else {
                continue;
            };
            let path = item.path();
            if file_type.is_dir() {
                if budget.directories.saturating_add(pending.len()) < MAX_APPLICATION_DIRECTORIES {
                    pending.push(path);
                }
                continue;
            }
            // Directory symlinks are deliberately not followed: otherwise a
            // single `loop -> .` entry recurses until the worker overflows its
            // stack. Symlinks whose own name ends in `.desktop` are still
            // accepted when their opened target is a bounded regular file.
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(body) = read_desktop_file(&path, budget) else {
                continue;
            };
            let mut in_entry = false;
            let mut has_entry = false;
            let mut name = None;
            let mut exec = None;
            let mut labels = DesktopLabels::default();
            let mut startup_wm_class = None;
            let mut icon = None;
            let mut hidden = false;
            let mut terminal = false;
            for line in body.lines() {
                if line.starts_with('[') {
                    in_entry = line == "[Desktop Entry]";
                    has_entry |= in_entry;
                    continue;
                }
                if !in_entry {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key {
                    "Name" => {
                        name.get_or_insert_with(|| value.to_string());
                    }
                    "Exec" => exec = Some(value.to_string()),
                    // The first nonempty plain Icon wins. Localized Icon
                    // and Desktop Action values do not change this row.
                    "Icon" if !value.trim().is_empty() => {
                        icon.get_or_insert_with(|| value.trim().to_string());
                    }
                    "StartupWMClass" if !value.trim().is_empty() && value.trim().len() <= 255 => {
                        startup_wm_class.get_or_insert_with(|| value.trim().to_owned());
                    }
                    "Hidden" | "NoDisplay" if value == "true" => hidden = true,
                    "Terminal" if value == "true" => terminal = true,
                    _ => labels.collect(key, value, locales),
                }
            }
            // Desktop IDs are relative paths with '/' replaced by '-'. An
            // override claims its ID before visibility and required launch
            // fields are checked: Hidden=true deletion stubs have neither
            // Name nor Exec. Unreadable files and files without the entry
            // group do not claim an ID.
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let id: Vec<u8> = relative
                .as_os_str()
                .as_encoded_bytes()
                .iter()
                .map(|&byte| if byte == b'/' { b'-' } else { byte })
                .collect();
            let desktop_id = std::str::from_utf8(&id)
                .ok()
                .and_then(|value| value.strip_suffix(".desktop"))
                .filter(|value| !value.is_empty() && value.len() <= 255)
                .map(str::to_owned);
            if !has_entry || !budget.desktop_ids.insert(id) {
                continue;
            }
            let (Some(name), Some(exec)) = (name, exec) else {
                continue;
            };
            if hidden {
                continue;
            }
            // Some desktop files supply only a localized name and an empty
            // Name=. Never make Enter launch an unlabeled first result.
            let name = if decode_desktop_string_escapes(&name).trim().is_empty() {
                let Some(id) = desktop_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
                else {
                    continue;
                };
                id.to_owned()
            } else {
                name
            };
            if seen.contains(&name) {
                continue;
            }
            let comment = labels.comment;
            let (label, aliases) = labels.resolve(&name);
            if label.trim().is_empty() {
                continue;
            }
            let command = expand_desktop_exec(&exec, &label, icon.as_deref(), Some(&path));
            if command.first().is_none_or(|program| program.is_empty()) {
                continue;
            }
            // A malformed Exec still claims its desktop-file ID, but must not
            // hide a different, launchable entry with the same display name.
            seen.insert(name.clone());
            let search = format!("{} {}", label.to_lowercase(), exec.to_lowercase());
            let mut entry = LaunchEntry::new(name, command, terminal, icon, search);
            if label != entry.name {
                entry.sort_key = lowercase_key(&label);
                entry.display_name = Some(label);
            }
            entry.description = comment.map(|(_, raw)| {
                let value = decode_desktop_string_escapes(raw);
                launcher_results::detail_line(value.trim(), 160)
            });
            entry.aliases = aliases;
            entry.from_desktop_file = true;
            entry.desktop_id = desktop_id;
            entry.startup_wm_class = startup_wm_class;
            entries.push(entry);
        }
    }
}

// Bound per-keystroke work in addition to the catalog's existing byte budget.
const MAX_DESKTOP_SEARCH_ALIASES: usize = 64;

fn valid_desktop_locale(locale: &str) -> bool {
    (1..=128).contains(&locale.len())
        && locale
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.' | b'@'))
}

/// Desktop Entry Specification §5. Drop the codeset and prefer a country
/// match over a modifier match when the exact translation is absent.
fn desktop_locale_order(locale: &str) -> Vec<String> {
    if !valid_desktop_locale(locale) {
        return Vec::new();
    }
    let (base, modifier) = locale.split_once('@').unwrap_or((locale, ""));
    let base = base.split_once('.').map_or(base, |(base, _)| base);
    let language = base.split_once('_').map_or(base, |(language, _)| language);
    if matches!(language, "" | "C" | "POSIX") {
        return Vec::new();
    }
    let mut order = Vec::with_capacity(4);
    for prefix in [base, language] {
        if !modifier.is_empty() {
            order.push(format!("{prefix}@{modifier}"));
        }
        order.push(prefix.to_owned());
        if base == language {
            break;
        }
    }
    order
}

/// Choose translations per field, independently of file order. A file with
/// hundreds of translations may fill the alias budget before our locale.
#[derive(Default)]
struct DesktopLabels<'a> {
    name: Option<(usize, &'a str)>,
    generic: Option<(usize, &'a str)>,
    comment: Option<(usize, &'a str)>,
    keywords: Option<(usize, &'a str)>,
    aliases: Vec<String>,
}

impl<'a> DesktopLabels<'a> {
    fn collect(&mut self, key: &str, value: &'a str, locales: &[String]) {
        let (field, rank) = match key.split_once('[') {
            Some((field, suffix)) => {
                let Some(locale) = suffix.strip_suffix(']').filter(|s| valid_desktop_locale(s))
                else {
                    return;
                };
                (field, locales.iter().position(|s| s == locale))
            }
            // Untranslated GenericName and Keywords are the last fallback
            // if the requested language has no matching field.
            None => (
                key,
                (key == "Comment" || !locales.is_empty()).then_some(locales.len()),
            ),
        };
        let selected = match field {
            "Name" => &mut self.name,
            "GenericName" => &mut self.generic,
            "Comment" => &mut self.comment,
            "Keywords" => &mut self.keywords,
            _ => return,
        };
        if let Some(rank) = rank
            && selected.is_none_or(|(best, _)| rank < best)
            && !value.trim().is_empty()
        {
            *selected = Some((rank, value));
        }
        if field != "Comment" && self.aliases.len() < MAX_DESKTOP_SEARCH_ALIASES {
            if field == "Keywords" {
                push_desktop_keyword_aliases(&mut self.aliases, value);
            } else {
                push_desktop_alias(&mut self.aliases, decode_desktop_string_escapes(value));
            }
        }
    }

    fn resolve(self, name: &str) -> (String, Vec<String>) {
        let clean = |raw: &str| {
            decode_desktop_string_escapes(raw).trim().replace(
                |ch: char| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'),
                " ",
            )
        };
        let fallback = clean(name);
        let label = self
            .name
            .map(|(_, raw)| clean(raw))
            .filter(|s| !s.is_empty());
        let mut preferred = Vec::new();
        if label.as_ref().is_some_and(|s| s != &fallback) {
            push_desktop_alias(&mut preferred, fallback.clone());
        }
        if let Some((_, generic)) = self.generic {
            push_desktop_alias(&mut preferred, decode_desktop_string_escapes(generic));
        }
        if let Some((_, keywords)) = self.keywords {
            push_desktop_keyword_aliases(&mut preferred, keywords);
        }
        let label = label.unwrap_or(fallback);
        if preferred.is_empty() {
            return (label, self.aliases);
        }
        let mut aliases = self.aliases;
        let primary = lowercase_key(&label);
        aliases.retain(|s| s != &primary && !preferred.contains(s));
        preferred.extend(
            aliases
                .into_iter()
                .take(MAX_DESKTOP_SEARCH_ALIASES - preferred.len()),
        );
        (label, preferred)
    }
}

fn push_desktop_alias(aliases: &mut Vec<String>, value: String) {
    if aliases.len() < MAX_DESKTOP_SEARCH_ALIASES {
        let value = lowercase_key(value.trim());
        if !value.is_empty() && !aliases.contains(&value) {
            aliases.push(value);
        }
    }
}

fn push_desktop_keyword_aliases(aliases: &mut Vec<String>, list: &str) {
    let mut escaped = false;
    // Only unescaped semicolons split the list. In particular, an even
    // number of backslashes before a separator does not escape it.
    for word in list.split(|ch| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        escaped = ch == '\\';
        ch == ';'
    }) {
        if aliases.len() >= MAX_DESKTOP_SEARCH_ALIASES {
            break;
        }
        push_desktop_alias(aliases, decode_desktop_value_escapes(word, true));
    }
}

fn read_desktop_file(path: &Path, budget: &mut ApplicationScanBudget) -> Option<String> {
    if budget.desktop_files >= MAX_DESKTOP_FILES || budget.desktop_bytes >= MAX_DESKTOP_TOTAL_BYTES
    {
        return None;
    }
    budget.desktop_files += 1;
    let remaining = MAX_DESKTOP_TOTAL_BYTES.saturating_sub(budget.desktop_bytes);
    let limit = remaining.min(MAX_DESKTOP_FILE_BYTES);
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let opened_metadata = file.metadata().ok()?;
    if !opened_metadata.is_file() || opened_metadata.len() > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    budget.desktop_bytes = budget.desktop_bytes.saturating_add(bytes.len() as u64);
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
fn parse_exec(exec: &str) -> Vec<String> {
    expand_desktop_exec(exec, "", None, None)
}

fn expand_desktop_exec(
    exec: &str,
    name: &str,
    icon: Option<&str>,
    path: Option<&Path>,
) -> Vec<String> {
    expand_exec_fields(split_exec(exec), name, icon, path).unwrap_or_default()
}

fn expand_exec_fields(
    args: Vec<String>,
    name: &str,
    icon: Option<&str>,
    path: Option<&Path>,
) -> Option<Vec<String>> {
    let mut expanded = Vec::new();
    for arg in args {
        if arg == "%i" {
            if let Some(icon) = icon.filter(|value| !value.is_empty()) {
                expanded.extend(["--icon".into(), icon.into()]);
            }
            continue;
        }
        let mut chars = arg.chars();
        let mut value = String::new();
        let mut had_code = false;
        while let Some(ch) = chars.next() {
            if ch != '%' {
                value.push(ch);
                continue;
            }
            had_code = true;
            match chars.next()? {
                '%' => value.push('%'),
                'c' => value.push_str(name),
                'k' => {
                    if let Some(path) = path {
                        value.push_str(&path.to_string_lossy());
                    }
                }
                code @ ('f' | 'F' | 'u' | 'U') => {
                    if matches!(code, 'F' | 'U') && arg != format!("%{code}") {
                        return None;
                    }
                }
                'd' | 'D' | 'n' | 'N' | 'v' | 'm' => {}
                _ => return None,
            }
        }
        // Preserve explicit empty argv from quoting, but omit arguments that
        // consist only of fields with no supplied value. Never parse inserted
        // name/icon/path data as field codes again.
        if !value.is_empty() || !had_code {
            expanded.push(value);
        }
    }
    Some(expanded)
}

/// Undo the desktop-entry *string* escapes (`\s \n \t \r \\`).
///
/// The specification applies these to every string value first, and only
/// then the Exec quoting rules. Wine writes `C:\\\\windows` and
/// `Start\\ Menu`, which mean `C:\\windows` and `Start\ Menu` after this
/// layer and `C:\windows` / `Start Menu` after quoting. An unknown escape is
/// kept as written for the quoting layer to interpret.
fn decode_desktop_string_escapes(value: &str) -> String {
    decode_desktop_value_escapes(value, false)
}

fn decode_desktop_value_escapes(value: &str, is_list: bool) -> String {
    let mut decoded = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }
        match chars.next() {
            Some('s') => decoded.push(' '),
            Some('n') => decoded.push('\n'),
            Some('t') => decoded.push('\t'),
            Some('r') => decoded.push('\r'),
            Some('\\') => decoded.push('\\'),
            Some(';') if is_list => decoded.push(';'),
            Some(other) => {
                decoded.push('\\');
                decoded.push(other);
            }
            None => decoded.push('\\'),
        }
    }
    decoded
}

fn split_exec(exec: &str) -> Vec<String> {
    // Desktop Exec quoting is deliberately small but handles the common quoted
    // argv form. Field expansion follows this step and never re-tokenizes values.
    let exec = decode_desktop_string_escapes(exec);
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut argument_started = false;
    for ch in exec.chars() {
        if escaped {
            argument_started = true;
            // Inside double quotes only `"`, `` ` ``, `$` and `\` are escapes;
            // any other backslash is literal (`"a\b"` is `a\b`).
            if quote == Some('"') && !matches!(ch, '"' | '`' | '$' | '\\') {
                current.push('\\');
            }
            current.push(ch);
            escaped = false;
            continue;
        }
        // Single quotes are literal: no escapes inside them.
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            argument_started = true;
            if ch == q {
                quote = None
            } else {
                current.push(ch)
            };
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if argument_started {
                args.push(std::mem::take(&mut current));
                argument_started = false;
            }
        } else {
            argument_started = true;
            current.push(ch);
        }
    }
    if argument_started {
        args.push(current);
    }
    args
}

/// The lock screen's one in-flight PAM authentication. `pam_authenticate`
/// blocks for seconds on a wrong password — arbitrarily long behind
/// pam_sss, fingerprint or faillock modules — so Enter hands the password
/// to a worker thread and the frame tick adopts the outcome here. The
/// password never crosses back: only the boolean does.
#[derive(Debug, Default)]
pub enum AuthAttempt {
    /// No authentication in flight; Enter submits the field.
    #[default]
    Idle,
    /// PAM is running on the worker. Enter is ignored; Esc still only
    /// clears the field — it cannot cancel the worker.
    Verifying(BackgroundJob<bool>),
}

/// What one frame-tick look at the PAM worker found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPoll {
    /// Still running, or no attempt exists: nothing to do.
    Pending,
    /// The worker finished; the password left with it, already wiped.
    Completed(bool),
    /// The OS refused the worker a thread, so no authentication ran. The
    /// progress row would be a lie; the caller clears it so Enter retries.
    Refused,
}

impl AuthAttempt {
    /// Whether a worker holds a password right now. A thread the OS
    /// refused never publishes, so it does not count: the frame tick
    /// retires its handle and Enter may submit again.
    fn is_verifying(&self) -> bool {
        matches!(self, Self::Verifying(job) if job.started())
    }

    /// Whether the worker's completion signal can still reach the event
    /// loop; an idle slot has nothing to cover.
    fn readiness_is_covered(&self) -> bool {
        match self {
            Self::Idle => true,
            Self::Verifying(job) => job.readiness_is_covered(),
        }
    }

    /// Install the worker started for the just-taken password. Returns
    /// false — dropping the offered job, whose worker still wipes its
    /// copy — when an attempt is already in flight: the lock screen runs
    /// exactly one.
    fn submit(&mut self, job: BackgroundJob<bool>) -> bool {
        if self.is_verifying() {
            return false;
        }
        *self = Self::Verifying(job);
        true
    }

    /// One frame-tick look. Completion and refusal both retire the slot to
    /// [`Self::Idle`]; a still-running worker changes nothing.
    fn poll(&mut self) -> AuthPoll {
        let Self::Verifying(job) = self else {
            return AuthPoll::Pending;
        };
        if !job.started() {
            *self = Self::Idle;
            return AuthPoll::Refused;
        }
        match job.take() {
            Some(authenticated) => {
                *self = Self::Idle;
                AuthPoll::Completed(authenticated)
            }
            None => AuthPoll::Pending,
        }
    }
}

/// Passwords held by a prompt or on their way to a worker. Overwriting on
/// drop keeps every exit — success, failure, a panicking worker, or a
/// spawn the OS refused dropping the unrun closure — on the zeroization
/// discipline the old inline path and [`SystemUiState::cancel`] keep.
#[derive(Default, PartialEq, Eq)]
pub struct ZeroizingPassword(pub(super) String);

impl std::fmt::Debug for ZeroizingPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Clone for ZeroizingPassword {
    fn clone(&self) -> Self {
        // Cloning panel state must never duplicate a password.
        Self::default()
    }
}

impl ZeroizingPassword {
    fn authenticate(&self) -> bool {
        authenticate_current_user(&self.0)
    }
}

impl Drop for ZeroizingPassword {
    fn drop(&mut self) {
        wipe_secret(&mut self.0);
    }
}

/// How much a secret buffer reserves up front, so a typed password does not
/// reallocate (and leave a copy behind) on every few keys.
const SECRET_INITIAL_CAPACITY: usize = 128;

/// Append to a secret without leaving a copy behind. A `String` that grows
/// reallocates and frees its old buffer as it was, so grow by hand and wipe
/// the old allocation first.
fn push_secret(secret: &mut String, ch: char) {
    if secret.capacity() - secret.len() < ch.len_utf8() {
        let capacity = secret
            .capacity()
            .saturating_mul(2)
            .max(SECRET_INITIAL_CAPACITY)
            .max(secret.len() + ch.len_utf8());
        let mut grown = String::with_capacity(capacity);
        grown.push_str(secret);
        wipe_secret(secret);
        *secret = grown;
    }
    secret.push(ch);
}

/// Remove a secret's last character and overwrite the bytes it left in the
/// spare capacity.
fn pop_secret(secret: &mut String) -> Option<char> {
    let ch = secret.pop()?;
    // SAFETY: only the spare capacity past `len` is written.
    let bytes = unsafe { secret.as_mut_vec() };
    for byte in bytes.spare_capacity_mut().iter_mut().take(ch.len_utf8()) {
        byte.write(0);
    }
    std::hint::black_box(&*bytes);
    Some(ch)
}

/// Overwrite every byte a secret buffer owns, spare capacity included, and
/// empty it. Bytes a backspace left past the end are covered too.
fn wipe_secret(secret: &mut String) {
    // SAFETY: zero bytes are valid UTF-8, and the length ends at 0.
    let bytes = unsafe { secret.as_mut_vec() };
    bytes.fill(0);
    for byte in bytes.spare_capacity_mut() {
        byte.write(0);
    }
    std::hint::black_box(&*bytes);
    bytes.clear();
}

/// Run PAM off the compositor thread: the password moves into the worker
/// and is wiped there on every outcome. The boolean result is adopted from
/// the frame tick, which runs the unlock or the failure row.
#[must_use]
pub fn start_authentication(password: String) -> BackgroundJob<bool> {
    let password = ZeroizingPassword(password);
    BackgroundJob::spawn(move || password.authenticate())
}

// Minimal dynamically-loaded PAM client. dlopen keeps builds working on
// machines that have the PAM runtime (needed to log in) but not libpam headers.
pub fn authenticate_current_user(password: &str) -> bool {
    unsafe { authenticate_pam(password).unwrap_or(false) }
}

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}
#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}
#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            c_int,
            *mut *const PamMessage,
            *mut *mut PamResponse,
            *mut c_void,
        ) -> c_int,
    >,
    appdata_ptr: *mut c_void,
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "C" fn pam_conversation(
    n: c_int,
    messages: *mut *const PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    if n <= 0 || messages.is_null() || responses.is_null() {
        return 19;
    }
    let password = &*(data as *const CString);
    let out = libc::calloc(n as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
    if out.is_null() {
        return 5;
    }
    for i in 0..n as isize {
        let message = *messages.offset(i);
        if message.is_null() {
            libc::free(out.cast());
            return 19;
        }
        let value = match (*message).msg_style {
            1 => password.as_ptr(),
            2 => b"\0".as_ptr().cast(),
            3 | 4 => b"\0".as_ptr().cast(),
            _ => {
                libc::free(out.cast());
                return 19;
            }
        };
        (*out.offset(i)).resp = libc::strdup(value);
    }
    *responses = out;
    0
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn authenticate_pam(password: &str) -> Result<bool, ()> {
    let lib = libc::dlopen(c"libpam.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
    if lib.is_null() {
        return Err(());
    }
    macro_rules! sym {
        ($name:literal, $ty:ty) => {{
            let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
            if p.is_null() {
                libc::dlclose(lib);
                return Err(());
            }
            std::mem::transmute::<*mut c_void, $ty>(p)
        }};
    }
    type Start = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const PamConv,
        *mut *mut c_void,
    ) -> c_int;
    type Auth = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type End = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    let start: Start = sym!("pam_start", Start);
    let auth: Auth = sym!("pam_authenticate", Auth);
    let end: End = sym!("pam_end", End);
    let pw = libc::getpwuid(libc::getuid());
    if pw.is_null() {
        libc::dlclose(lib);
        return Err(());
    }
    let user = CStr::from_ptr((*pw).pw_name);
    let Ok(password) = CString::new(password) else {
        libc::dlclose(lib);
        return Err(());
    };
    let conv = PamConv {
        conv: Some(pam_conversation),
        appdata_ptr: (&password as *const CString).cast_mut().cast(),
    };
    let mut handle = std::ptr::null_mut();
    let mut result = start(c"login".as_ptr(), user.as_ptr(), &conv, &mut handle);
    if result == 0 {
        result = auth(handle, 0);
    }
    if !handle.is_null() {
        end(handle, result);
    }
    libc::dlclose(lib);
    // `CString` only clears its first byte on drop; this copy of the
    // password is wiped whole.
    let mut bytes = password.into_bytes_with_nul();
    bytes.fill(0);
    std::hint::black_box(&bytes);
    Ok(result == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dnd_label_width_reserves_the_wider_text_state() {
        let label = "-  Do Not Disturb";
        let width = |text: &str| if text.ends_with("[ off ]") { 193 } else { 190 };
        for enabled in [true, false] {
            let text = SystemUiState::dnd_text(label, enabled);
            assert_eq!(SystemUiState::dnd_label_width(&text, width), Some(193));
        }
        assert_eq!(
            SystemUiState::dnd_label_width("unrecognized [ status ]", width),
            None
        );
    }

    use crate::jwm::features::system_controls::{AudioDevice, AudioDirection};

    fn long_launcher() -> SystemUiState {
        let names: Vec<_> = (0..30).map(|i| format!("App {i:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(|name| (name.as_str(), false)).collect();
        launcher_with(&borrowed, "")
    }

    #[test]
    fn search_pages_resize_with_the_output_and_keep_the_keyboard_selection_in_view() {
        let mut launcher = long_launcher();
        launcher.fit_search_lists([1280., 360.]);
        let page = launcher.overlay_parts().scroll.unwrap().visible;
        assert!((1..12).contains(&page));
        launcher.jump_selection(true);
        assert_eq!(launcher.selected_launch().unwrap().id, "App 29");
        assert_eq!(launcher.overlay_parts().selected, Some(page - 1));
        assert_eq!(launcher.visible_row_target(page - 1), Some(29));
        assert_eq!(launcher.visible_row_target(page), None);
        launcher.page_selection(-1);
        assert_eq!(
            launcher.selected_launch().unwrap().id,
            format!("App {:02}", 29 - page)
        );
        let before = launcher.overlay_parts();
        assert_eq!(before.scroll.unwrap().first, 30 - 2 * page);
        assert_eq!(launcher.clone().overlay_parts().items, before.items);

        // A wheel tick against an edge must not detach the viewport.
        launcher.jump_selection(true);
        assert_eq!(launcher.scroll_list(1.), Some(false));
        launcher.fit_search_lists([1280., 2_000.]);
        assert_eq!(launcher.overlay_parts().selected, Some(11));
        launcher.fit_search_lists([1280., 1.]);
        assert_eq!(launcher.overlay_parts().selected, Some(0));
        assert_eq!(launcher.overlay_parts().items, ["App 29"]);
        launcher.fit_search_lists([1280., 2_000.]);
        launcher.page_selection(-1);
        assert_eq!(launcher.selected_launch().unwrap().id, "App 17");
    }

    #[test]
    fn short_launcher_pages_number_only_complete_results_across_fractional_scroll_and_resize() {
        let mut launcher = long_launcher();
        launcher.fit_search_lists([1280., 360.]);
        let page = launcher.overlay_parts().scroll.unwrap().visible;
        assert!((1..=9).contains(&page));
        assert_eq!(launcher.scroll_list(4.25), Some(true));
        let viewport = launcher.list_viewport().unwrap();
        assert_eq!(viewport.rows, page + 1);
        assert_eq!(viewport.visible_rows, page);
        assert_eq!(launcher.visible_row_target(0), Some(4));
        assert_eq!(launcher.visible_row_target(page), Some(4 + page));
        assert_eq!(launcher.select_launcher_shortcut(page - 1), None);
        assert_eq!(launcher.selected_launch().unwrap().id, "App 00");
        if page > 1 {
            assert_eq!(launcher.select_launcher_shortcut(0), Some(true));
            assert_eq!(launcher.selected_launch().unwrap().id, "App 05");
        }
        launcher.fit_search_lists([1280., 2_000.]);
        assert_eq!(launcher.pointer_scroll_fraction(), 0.25);
        assert_eq!(launcher.visible_row_target(0), Some(4));
        launcher.fit_search_lists([1280., 360.]);
        launcher.scroll_list(1_000.);
        launcher.fit_search_lists([1280., 2_000.]);
        assert_eq!(launcher.visible_row_target(0), Some(18));
        launcher.fit_search_lists([1280., 360.]);
        assert_eq!(launcher.visible_row_target(0), Some(18));
        launcher.move_selection(1);
        assert!(launcher.overlay_parts().selected.is_some());
    }

    #[test]
    fn compact_clipboard_keeps_status_confirmations_and_metadata_on_the_same_page() {
        let names: Vec<_> = (0..30).map(|i| format!("Entry {i:02}")).collect();
        let history = clipboard_history(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.fit_search_lists([1280., 480.]);
        let page = panel.overlay_parts().scroll.unwrap().visible;
        assert!((1..14).contains(&page));
        panel.jump_selection(true);
        assert_eq!(panel.selected_clipboard(), Some(29));
        assert_eq!(panel.overlay_parts().selected, Some(page - 1));
        assert_eq!(panel.clipboard_details()[page - 1], "30  ·  8 chars");
        panel.page_selection(-1);
        assert_eq!(panel.selected_clipboard(), Some(29 - page));
        let before = panel.overlay_parts();
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::All));
        panel.fit_search_lists([1280., 480.]);
        let prompt = panel.overlay_parts();
        let copies = page.saturating_sub(2).max(1);
        assert_eq!(panel.clipboard_details().len(), copies);
        assert_eq!(prompt.items.len(), copies + 2);
        assert!(prompt.items.last().unwrap().contains("Clear all 30"));
        assert_eq!(panel.visible_row_target(0), None);
        assert!(panel.cancel_clipboard_clear());
        panel.fit_search_lists([1280., 480.]);
        assert_eq!(panel.overlay_parts().items, before.items);
        panel.set_clipboard_message("Status");
        panel.fit_search_lists([1280., 480.]);
        assert_eq!(panel.overlay_parts().items.len(), copies + 2);
        assert_eq!(panel.visible_row_target(copies), None);
        panel.set_clipboard_message("");
        panel.fit_search_lists([1280., 2_000.]);
        assert_eq!(panel.overlay_parts().scroll.unwrap().visible, 14);
    }

    #[test]
    fn tiny_clipboard_confirmation_replaces_the_list_without_leaking_the_query_or_copy() {
        let mut history = clipboard_history(&["private A", "private B", "private C"]);
        history.toggle_pin(0).unwrap();
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "private".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        panel.fit_search_lists([1280., 220.]);
        panel.scroll_list(1.25);
        let before = panel.overlay_parts();
        for (scope, question) in [
            (ClipboardClearScope::Unpinned, ["Clear 2?", "Keep 1 pin"]),
            (ClipboardClearScope::All, ["Clear all 3?", "Delete 1 pin"]),
        ] {
            assert!(panel.request_clipboard_clear(&history, scope));
            panel.fit_search_lists([1280., 220.]);
            let dialog = panel.overlay_parts();
            assert_eq!(dialog.items, question);
            assert!(dialog.query.is_none() && dialog.icons.is_none() && dialog.scroll.is_none());
            assert!(dialog.selected.is_none() && panel.clipboard_details().is_empty());
            assert_eq!(panel.visible_row_target(0), None);
            assert!(panel.cancel_clipboard_clear());
            panel.fit_search_lists([1280., 220.]);
            let after = panel.overlay_parts();
            assert_eq!(after.items, before.items);
            assert_eq!(after.query, before.query);
            assert_eq!(panel.pointer_scroll_fraction(), 0.25);
        }
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn tall_narrow_clipboard_keeps_the_pin_scope_legible_after_resizing() {
        let mut history = clipboard_history(&["private A", "private B", "private C"]);
        history.toggle_pin(0).unwrap();
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.fit_search_lists([320., 800.]);
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::Unpinned));
        panel.fit_search_lists([320., 800.]);
        assert_eq!(panel.overlay_parts().items, ["Clear 2?", "Keep 1 pin"]);
        panel.fit_search_lists([4_000., 800.]);
        let parts = panel.overlay_parts();
        assert!(
            parts
                .items
                .last()
                .unwrap()
                .contains("2 unpinned across history? Keep 1 pinned")
        );
        assert!(parts.selected.is_none());
        panel.fit_search_lists([320., 800.]);
        assert_eq!(panel.overlay_parts().items, ["Clear 2?", "Keep 1 pin"]);
        assert!(panel.cancel_clipboard_clear());
        assert_eq!(panel.overlay_parts().items.len(), 3);
        panel.fit_search_lists([320., 800.]);
        assert_eq!(panel.overlay_parts().items.len(), 3);
    }

    #[test]
    fn media_refresh_preserves_the_scrolled_compact_page_and_full_queue() {
        use crate::jwm::features::media_library::MediaKind;
        let names: Vec<_> = (0..30).map(|i| format!("Song {i:02}")).collect();
        let catalog = media_catalog(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let open = || SystemUiState::media_library(MediaKind::Music, Some(&catalog), false);
        let mut panel = open();
        panel.fit_search_lists([1280., 480.]);
        let page = panel.overlay_parts().scroll.unwrap().visible;
        assert!((1..12).contains(&page));
        panel.scroll_list(1_000.);
        assert_eq!(panel.visible_row_target(0), Some(30 - page));
        panel.refresh_media_library(open());
        panel.fit_search_lists([1280., 480.]);
        assert_eq!(panel.visible_row_target(0), Some(30 - page));
        assert_eq!(panel.media_library_paths(true).len(), 30);
        assert_eq!(panel.visible_row_target(page), None);
        panel.page_selection(1);
        assert_eq!(
            panel.media_library_paths(false),
            [format!("/Music/Song {page:02}.flac")]
        );
    }

    #[test]
    fn launcher_shortcuts_start_at_the_first_fully_visible_result() {
        let names: Vec<_> = (0..30).map(|index| format!("App {index:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(|name| (name.as_str(), false)).collect();
        let mut launcher = launcher_with(&borrowed, "");
        assert!(launcher.overlay_parts().hint.contains("Ctrl+1–9"));
        assert_eq!(launcher.select_launcher_shortcut(0), Some(false));
        assert_eq!(launcher.scroll_list(5.25), Some(true));
        assert_eq!(launcher.select_launcher_shortcut(0), Some(true));
        assert_eq!(launcher.selected_launch().unwrap().id, "App 06");
        assert_eq!(launcher.select_launcher_shortcut(8), Some(true));
        assert_eq!(launcher.selected_launch().unwrap().id, "App 14");
        assert_eq!(launcher.select_launcher_shortcut(9), None);
        assert_eq!(launcher.selected_launch().unwrap().id, "App 14");
    }

    #[test]
    fn launcher_shortcuts_require_a_ranked_result() {
        for query in ["apps: absent", "1+1", "> echo hi"] {
            let mut state = launcher_with(&[("alpha", false)], "");
            for ch in query.chars() {
                state.push_char(ch);
            }
            assert!(!state.launcher_shortcuts_enabled(), "{query}");
            assert_eq!(state.select_launcher_shortcut(0), None);
            assert!(!state.overlay_parts().hint.contains("Ctrl+1–9"));
        }
    }

    #[test]
    fn fractional_launcher_scroll_moves_viewport_without_changing_selection() {
        let names: Vec<_> = (0..30).map(|index| format!("App {index:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(|name| (name.as_str(), false)).collect();
        let mut launcher = launcher_with(&borrowed, "");
        assert_eq!(launcher.scroll_list(0.25), Some(true));
        assert_eq!(launcher.pointer_scroll_fraction(), 0.25);
        let parts = launcher.overlay_parts();
        assert_eq!(
            parts.items.len(),
            13,
            "one extra row covers the fractional bottom"
        );
        assert_eq!(parts.scroll.unwrap().visible, 12);
        assert_eq!(launcher.scroll_list(12.0), Some(true));
        assert!(matches!(
            &launcher,
            SystemUiState::Launcher { selected: 0, .. }
        ));
        assert_eq!(launcher.overlay_parts().selected, None);
        assert_eq!(launcher.visible_row_target(0), Some(12));
        launcher.move_selection(1);
        assert_eq!(launcher.pointer_scroll_fraction(), 0.0);
        assert_eq!(launcher.overlay_parts().selected, Some(1));
        assert_eq!(launcher.overlay_parts().scroll.unwrap().first, 0);
    }

    #[test]
    fn fractional_info_scroll_clamps_and_keyboard_continues_from_its_view() {
        let mut panel = SystemUiState::info("Test", (0..60).map(|i| format!("Line {i}")).collect());
        assert_eq!(panel.scroll_list(4.75), Some(true));
        assert_eq!(panel.overlay_parts().scroll.unwrap().first, 4);
        panel.move_selection(1);
        assert_eq!(panel.overlay_parts().scroll.unwrap().first, 5);
        assert_eq!(panel.pointer_scroll_fraction(), 0.0);
        assert_eq!(panel.scroll_list(1e9), Some(true));
        assert_eq!(panel.overlay_parts().scroll.unwrap().first, 32);
        assert_eq!(panel.scroll_list(1.0), Some(false));
        assert_eq!(panel.scroll_list(f64::NAN), Some(false));
        panel.push_char('Z');
        assert_eq!(panel.pointer_scroll_fraction(), 0.0);
        assert_eq!(panel.scroll_list(1.0), Some(false));
        assert_eq!(SystemUiState::lock().scroll_list(1.0), None);
    }

    #[test]
    fn fractional_notifications_keep_strip_icons_and_targets_aligned() {
        use crate::jwm::features::notifications::NotificationAction;
        let rows: Vec<_> = (0..30)
            .map(|id| ListRow {
                key: id.to_string(),
                text: format!("Notice {id}"),
                data: RowData::Notification {
                    id,
                    sender: None,
                    cursor: 0,
                    actions: vec![NotificationAction {
                        key: "open".into(),
                        label: "Open".into(),
                    }],
                },
            })
            .collect();
        let mut panel = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows,
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            row_icons: (0..30).map(|i| Some(format!("icon-{i}"))).collect(),
            selected: 2,
            message: "Status".into(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: String::new(),
        };
        assert_eq!(panel.scroll_list(3.5), Some(true));
        assert_eq!(panel.notification_strip_visible_row(), Some(0));
        assert_eq!(panel.visible_row_target(0), None);
        assert_eq!(panel.visible_row_target(1), Some(3));
        let parts = panel.overlay_parts();
        assert_eq!(parts.selected, None);
        let icons = parts.icons.unwrap();
        assert_eq!(icons.len(), parts.items.len());
        assert_eq!(icons[0], None);
        assert_eq!(icons[1].as_deref(), Some("icon-3"));
        assert_eq!(parts.items.last().map(String::as_str), Some("  Status"));
        assert_eq!(panel.scroll_list(5.0), Some(true));
        assert_eq!(panel.notification_strip_visible_row(), None);
        assert_eq!(panel.visible_row_target(0), Some(7));
        assert!(matches!(
            &panel,
            SystemUiState::ListPanel { selected: 2, .. }
        ));
        panel.move_selection(1);
        assert_eq!(panel.overlay_parts().selected, Some(3));
    }

    #[test]
    fn fractional_viewports_follow_items_when_async_lists_refresh() {
        use crate::jwm::features::media_library::MediaKind;
        use crate::jwm::features::notifications::NotificationRequest;
        let names: Vec<_> = (0..30).map(|i| format!("Track {i:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(String::as_str).collect();
        let mut media =
            SystemUiState::media_library(MediaKind::Music, Some(&media_catalog(&borrowed)), false);
        media.scroll_list(4.25);
        let first_key = media.list_viewport_anchor().unwrap().key;
        let mut next = vec!["New earlier track"];
        next.extend(borrowed.iter().copied());
        media.refresh_media_library(SystemUiState::media_library(
            MediaKind::Music,
            Some(&media_catalog(&next)),
            false,
        ));
        assert_eq!(media.list_viewport_anchor().unwrap().key, first_key);
        assert_eq!(media.pointer_scroll_fraction(), 0.25);
        assert_eq!(media.overlay_parts().scroll.unwrap().first, 5);

        let mut center = crate::jwm::features::NotificationCenter::new();
        for id in 0..30 {
            center.push(
                &NotificationRequest {
                    summary: format!("Notice {id}"),
                    ..Default::default()
                },
                1_000,
                false,
            );
        }
        let mut notices = SystemUiState::notification_center(&center, 2_000);
        notices.scroll_list(4.25);
        let selected = notices.selected_notification_cursor();
        let first_key = notices.list_viewport_anchor().unwrap().key;
        center.push(
            &NotificationRequest {
                summary: "New incoming notice".into(),
                ..Default::default()
            },
            2_000,
            false,
        );
        notices.refresh_notification_center(&center, 2_000);
        assert_eq!(notices.selected_notification_cursor(), selected);
        assert_eq!(notices.list_viewport_anchor().unwrap().key, first_key);
        assert_eq!(notices.overlay_parts().scroll.unwrap().first, 5);
        assert_eq!(notices.pointer_scroll_fraction(), 0.25);

        let history = clipboard_history(&borrowed);
        let mut clipboard = SystemUiState::clipboard_picker(&history);
        clipboard.scroll_list(4.25);
        clipboard.push_clipboard_query('T', &history);
        assert_eq!(clipboard.pointer_scroll_fraction(), 0.0);
        assert_eq!(clipboard.overlay_parts().scroll.unwrap().first, 0);
    }

    fn media_catalog(names: &[&str]) -> crate::jwm::features::media_library::MediaCatalog {
        use crate::jwm::features::media_library::{MediaCatalog, MediaEntry, MediaKind};
        MediaCatalog {
            kind: MediaKind::Music,
            entries: names
                .iter()
                .map(|name| MediaEntry {
                    path: format!("/Music/{name}.flac"),
                    label: (*name).into(),
                })
                .collect::<Vec<_>>()
                .into(),
            message: "ready".into(),
        }
    }

    #[test]
    fn shell_backspace_erases_one_extended_grapheme_and_keeps_the_scalar_limit() {
        let mut query = String::new();
        let units = ["界", "e\u{301}", "葛\u{e0100}", "👩🏽‍💻", "🇨🇳", "🇦🇺", "1️⃣"];
        for unit in units {
            for ch in unit.chars() {
                assert!(push_shell_query(&mut query, ch));
            }
        }
        for i in (0..units.len()).rev() {
            assert!(pop_shell_query(&mut query));
            assert_eq!(query, units[..i].concat());
        }
        assert!(!pop_shell_query(&mut query));
        query.push('a');
        for _ in 1..MAX_SHELL_QUERY_CHARS {
            assert!(push_shell_query(&mut query, '\u{301}'));
        }
        assert!(!push_shell_query(&mut query, '\u{301}'));
        assert!(pop_shell_query(&mut query));
        assert!(query.is_empty());
    }

    #[test]
    fn shell_word_edit_keeps_separators_whole() {
        let mut query = "左\u{3000}\u{301}右/👩🏽‍💻  ".to_owned();
        delete_last_query_word(&mut query);
        assert_eq!(query, "左\u{3000}\u{301}");
        delete_last_query_word(&mut query);
        assert!(query.is_empty());
        for empty in ["", "  ", "\u{3000}\u{301}"] {
            let mut query = empty.to_owned();
            delete_last_query_word(&mut query);
            assert!(query.is_empty());
        }
    }

    #[test]
    fn word_edit_refreshes_info_wallpaper_and_media_results() {
        use crate::jwm::features::media_library::MediaKind;

        let history = clipboard_history(&[]);
        let catalog = media_catalog(&["Indigo River"]);
        for mut panel in [
            SystemUiState::info("KEYS", vec!["Indigo River".into()]),
            SystemUiState::wallpaper_picker(&["/walls/Indigo River.png".into()], "", "/walls"),
            SystemUiState::media_library(MediaKind::Music, Some(&catalog), false),
            SystemUiState::media_library(MediaKind::Video, Some(&catalog), false),
        ] {
            for ch in "indigo missing".chars() {
                panel.push_char(ch);
            }
            assert!(!panel.overlay_text().contains("Indigo"));
            panel.delete_search_word(&history);
            assert_eq!(panel.search_query(), Some("indigo "));
            assert!(panel.overlay_text().contains("Indigo"));
            for ch in "👩🏽‍💻".chars() {
                panel.push_char(ch);
            }
            panel.backspace();
            assert_eq!(panel.search_query(), Some("indigo "));
            assert!(panel.overlay_text().contains("Indigo"));
        }
    }

    #[test]
    fn word_edit_excludes_lock_and_passphrase_fields() {
        let history = clipboard_history(&[]);
        let notices = crate::jwm::features::NotificationCenter::new();
        let mut wifi_picker = SystemUiState::wifi_picker("");
        wifi_picker.set_wifi_networks(&[wifi("Cafe", false)]);
        wifi_picker.prompt_wifi_passphrase();
        for mut panel in [SystemUiState::lock(), wifi_picker] {
            panel.push_char('x');
            assert_eq!(panel.search_query(), None);
            let before = panel.overlay_parts();
            panel.delete_search_word(&history);
            for change in [
                QueryRevision::Undo,
                QueryRevision::Redo,
                QueryRevision::Replace('y'),
            ] {
                assert!(!panel.revise_search_query(change, &history, &notices));
            }
            assert_eq!(panel.overlay_parts(), before);
        }
    }

    #[test]
    fn incremental_library_filter_agrees_with_full_search_after_every_edit() {
        use crate::jwm::features::media_library::MediaKind;

        let catalog = media_catalog(&["ΟΣ", "ΟΣΑ", "曲目 Live", "LIVE 曲目", "İstanbul", "Other"]);
        for kind in [MediaKind::Music, MediaKind::Video] {
            for text in ["ΟΣΑ", "live　 曲目", "İstan", "no results", "  "] {
                let mut panel = SystemUiState::media_library(kind, Some(&catalog), false);
                panel.move_selection(3);
                for ch in text.chars() {
                    let mut reference = panel.clone();
                    if let SystemUiState::ListPanel { query, .. } = &mut reference {
                        query.push(ch);
                    }
                    reference.refresh_matches();
                    panel.push_char(ch);
                    assert_eq!(
                        panel.media_library_paths(true),
                        reference.media_library_paths(true)
                    );
                    assert_eq!(panel.overlay_parts(), reference.overlay_parts());
                }
                while panel.has_search_query() {
                    panel.backspace();
                }
                assert_eq!(panel.media_library_paths(true).len(), catalog.entries.len());
            }
        }
    }

    #[test]
    fn library_edits_inside_a_query_recover_matches_outside_the_filtered_rows() {
        use crate::jwm::features::media_library::MediaKind;

        let names = ["Cat", "Cast", "A曲", "Pilots", "River Fox"];
        let catalog = media_catalog(&names);
        let paths = names.map(|name| PathBuf::from(format!("/walls/{name}.jpg")));
        let mut wallpapers = SystemUiState::wallpaper_picker(&paths, "", "/walls");
        wallpapers.set_wallpaper_scope(crate::backend::api::WallpaperScope::Images);
        let clips = clipboard_history(&[]);
        let notices = crate::jwm::features::NotificationCenter::new();
        for mut panel in [
            wallpapers,
            SystemUiState::media_library(MediaKind::Music, Some(&catalog), false),
            SystemUiState::media_library(MediaKind::Video, Some(&catalog), false),
        ] {
            for (initial, left, select, ch, edited, name) in [
                ("cat", 1, false, 's', "cast", "Cast"),
                ("曲", 1, false, 'a', "a曲", "A曲"),
                ("pilot👩🏽‍💻", 0, true, 's', "pilots", "Pilots"),
                ("foxriver", 5, false, '　', "fox　river", "River Fox"),
            ] {
                panel.clear_search_query();
                for ch in initial.chars() {
                    panel.push_char(ch);
                }
                for _ in 0..left {
                    assert!(panel.move_search_cursor(QueryMove::Character, false, false, false));
                }
                if select {
                    assert!(panel.move_search_cursor(QueryMove::Character, false, true, false));
                }
                let cursor = panel.search_cursor();
                panel.push_char(ch);
                assert_eq!(panel.search_query(), Some(edited));
                let (_, rows, selected) = panel.list_panel().unwrap();
                assert_eq!(rows.len(), 1, "{edited}");
                assert!(rows[selected].key.contains(name));
                assert!(panel.revise_search_query(QueryRevision::Undo, &clips, &notices));
                assert_eq!(panel.search_query(), Some(initial));
                assert_eq!(panel.search_cursor(), cursor);
                assert!(panel.revise_search_query(QueryRevision::Redo, &clips, &notices));
                assert_eq!(panel.search_query(), Some(edited));
                assert!(panel.list_panel().unwrap().1[0].key.contains(name));
            }
        }
    }

    #[test]
    fn narrowing_wallpaper_search_reuses_rows_and_clearing_recovers_all_images() {
        let paths = [PathBuf::from("/walls/a.png"), PathBuf::from("/walls/b.png")];
        let mut panel = SystemUiState::wallpaper_picker(&paths, "/walls/b.png", "/walls");
        let selected = panel.selected_wallpaper().unwrap().as_ptr();
        for ch in "b.png".chars() {
            panel.push_char(ch);
            assert_eq!(panel.selected_wallpaper().map(str::as_ptr), Some(selected));
        }
        panel.clear_search_query();
        assert_eq!(panel.selected_wallpaper(), Some("/walls/b.png"));
        panel.move_selection(-1);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/a.png"));
    }

    #[test]
    fn query_undo_after_a_media_scan_uses_the_new_catalog() {
        use crate::jwm::features::media_library::MediaKind;
        let clips = clipboard_history(&[]);
        let notices = crate::jwm::features::NotificationCenter::new();
        let library = |names: &[&str]| {
            SystemUiState::media_library(MediaKind::Music, Some(&media_catalog(names)), false)
        };
        let mut panel = library(&["Album Old", "Other"]);
        for ch in "album".chars() {
            panel.push_char(ch);
        }
        panel.clear_search_query();
        panel.refresh_media_library(library(&["Album New", "Other"]));
        assert!(panel.revise_search_query(QueryRevision::Undo, &clips, &notices));
        assert_eq!(panel.media_library_paths(true), ["/Music/Album New.flac"]);
        assert!(panel.revise_search_query(QueryRevision::Redo, &clips, &notices));
        assert_eq!(panel.media_library_paths(true).len(), 2);
    }

    #[test]
    fn media_library_refresh_preserves_query_selection_and_filtered_queue() {
        use crate::jwm::features::media_library::MediaKind;
        let mut panel = SystemUiState::media_library(
            MediaKind::Music,
            Some(&media_catalog(&["Album One", "Album Two", "Other"])),
            false,
        );
        for ch in "album".chars() {
            panel.push_char(ch);
        }
        panel.move_selection(1);
        assert_eq!(panel.media_library_paths(false), ["/Music/Album Two.flac"]);
        panel.refresh_media_library(SystemUiState::media_library(
            MediaKind::Music,
            Some(&media_catalog(&[
                "Album New",
                "Album One",
                "Album Two",
                "Other",
            ])),
            false,
        ));
        assert_eq!(panel.media_library_paths(false), ["/Music/Album Two.flac"]);
        assert_eq!(
            panel.media_library_paths(true),
            [
                "/Music/Album Two.flac",
                "/Music/Album New.flac",
                "/Music/Album One.flac"
            ]
        );
        assert!(panel.has_search_query());
        panel.clear_search_query();
        assert_eq!(panel.media_library_paths(true).len(), 4);
        assert!(!panel.has_search_query());
    }

    #[test]
    fn media_library_empty_and_unicode_search_do_not_activate_a_status_row() {
        use crate::jwm::features::media_library::MediaKind;
        let mut panel = SystemUiState::media_library(MediaKind::Music, None, true);
        assert!(panel.media_library_paths(false).is_empty());
        panel.push_char('曲');
        panel.refresh_media_library(SystemUiState::media_library(
            MediaKind::Music,
            Some(&media_catalog(&["歌曲 live", "Album One"])),
            false,
        ));
        assert_eq!(panel.media_library_paths(false), ["/Music/歌曲 live.flac"]);
        panel.push_char('x');
        assert!(panel.media_library_paths(true).is_empty());
        panel.backspace();
        assert_eq!(panel.media_library_paths(false).len(), 1);
        assert_eq!(panel.panel_kind(), Some("music_player"));
        let before = panel.media_library_paths(false);
        panel.refresh_media_library(SystemUiState::media_library(MediaKind::Video, None, false));
        assert_eq!(panel.media_library_paths(false), before);
    }

    #[test]
    fn an_accent_can_restore_a_media_row_hidden_by_the_previous_letter() {
        use crate::jwm::features::media_library::MediaKind;
        let mut panel = SystemUiState::media_library(
            MediaKind::Music,
            Some(&media_catalog(&["Café", "Cafe", "Cafe\u{301}"])),
            false,
        );
        for ch in "cafe".chars() {
            panel.push_char(ch);
        }
        assert!(
            !panel
                .media_library_paths(true)
                .contains(&"/Music/Café.flac".to_owned())
        );
        panel.push_char('\u{301}');
        let paths = panel.media_library_paths(true);
        assert_eq!(paths.len(), 2);
        for name in ["Café", "Cafe\u{301}"] {
            assert!(paths.contains(&format!("/Music/{name}.flac")));
        }
        assert_eq!(panel.overlay_parts().query.as_deref(), Some("cafe\u{301}"));
        panel.backspace();
        assert_eq!(panel.media_library_paths(true).len(), 3);
    }

    /// Every byte a secret buffer owns, spare capacity included.
    fn owned_bytes(secret: &mut String) -> Vec<u8> {
        // SAFETY: the helpers under test keep every byte up to the capacity
        // initialized (typed text or written zeros).
        let bytes = unsafe { secret.as_mut_vec() };
        unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.capacity()) }.to_vec()
    }

    #[test]
    fn secret_buffers_leave_no_typed_bytes_behind() {
        let mut secret = String::new();
        for ch in "hunter2".chars() {
            push_secret(&mut secret, ch);
        }
        assert_eq!(secret, "hunter2");
        assert!(
            secret.capacity() >= SECRET_INITIAL_CAPACITY,
            "one allocation holds a typed password"
        );
        // A backspace takes the character out of the spare capacity too.
        assert_eq!(pop_secret(&mut secret), Some('2'));
        assert_eq!(secret, "hunter");
        assert_eq!(owned_bytes(&mut secret)[secret.len()], 0);

        // Growing past the reserve copies into a new buffer.
        let long: String = std::iter::repeat_n('x', SECRET_INITIAL_CAPACITY + 10).collect();
        for ch in long.chars() {
            push_secret(&mut secret, ch);
        }
        assert_eq!(secret, format!("hunter{long}"));

        wipe_secret(&mut secret);
        assert!(secret.is_empty());
        assert!(owned_bytes(&mut secret).iter().all(|byte| *byte == 0));
        assert_eq!(pop_secret(&mut secret), None);
    }

    #[test]
    fn the_lock_card_wipes_what_backspace_and_clear_leave() {
        let mut state = SystemUiState::Locked {
            scope: LockScope::Session,
            password: String::new(),
            message: String::new(),
            clock: String::new(),
            date: String::new(),
            caps_lock: false,
            now_playing: None,
            auth: Default::default(),
        };
        for ch in "secret".chars() {
            state.push_char(ch);
        }
        state.backspace();
        let SystemUiState::Locked { password, .. } = &mut state else {
            unreachable!("still locked");
        };
        assert_eq!(password, "secre");
        assert_eq!(owned_bytes(password)[5], 0, "the erased 't' is gone");
        assert!(state.clear_lock_password());
        let SystemUiState::Locked { password, .. } = &mut state else {
            unreachable!("still locked");
        };
        assert!(owned_bytes(password).iter().all(|byte| *byte == 0));
    }

    #[test]
    fn native_bar_controls_keep_scope_clear_and_support_keyboard_and_wheel() {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            status_bar: Some(BarControls {
                monitor: 3,
                position: xbar_core::placement::BarEdge::Left,
                thickness: 48,
                padding: 8,
            }),
            ..Default::default()
        });
        for kind in [
            ControlKind::BarPosition,
            ControlKind::BarThickness,
            ControlKind::BarPadding,
        ] {
            state.restore_control_selection_kind(Some(kind), 0);
            assert_eq!(state.activate_control(), Some(kind));
            let parts = state.overlay_parts();
            let row = parts.selected.unwrap();
            assert_eq!(state.wheel_slider_step(row, -1), Some((kind, SLIDER_STEP)));
            assert_eq!(state.wheel_slider_step(row, 1), Some((kind, -SLIDER_STEP)));
            let text = &parts.items[row];
            if kind == ControlKind::BarPosition {
                assert!(text.contains("screen 3") && text.contains("left"));
            } else {
                assert!(text.contains("all screens") && text.contains("px"));
            }
            assert!(parts.hint.contains("Saved automatically"));
        }
    }

    #[test]
    fn control_center_builds_rows_for_available_controls() {
        // Volume and brightness present, DND on, night light off.
        let state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            do_not_disturb: true,
            ..Default::default()
        });
        assert_eq!(state.selected_control(), Some(ControlKind::Volume));
        let parts = state.overlay_parts();
        // volume, brightness, night light, DND, caffeine, lock, session
        assert_eq!(parts.items.len(), 7);
        assert!(parts.items[0].contains("45%"));
        assert!(parts.items[1].contains("60%"));
        assert!(parts.items[2].contains("[ off ]"), "night light off");
        assert!(parts.items[3].contains("[ on ]"), "DND on");
        assert!(parts.items[4].contains("[ off ]"), "caffeine off");

        // No audio, no backlight: only the toggles and actions remain.
        let state = SystemUiState::control_center(&ControlCenterInputs::default());
        assert_eq!(state.selected_control(), Some(ControlKind::NightLight));
        assert_eq!(state.overlay_parts().items.len(), 5);
    }

    /// The Input row is the panel's mic-mute indicator: a muted source swaps
    /// the microphone icon for the slashed one the OSD shows, while an
    /// unmuted — or never-read — flag keeps the row byte-for-byte what it
    /// was before the row learned the flag.
    #[test]
    fn the_input_row_wears_the_muted_microphone_icon() {
        let input_label = |mic_muted: Option<bool>| {
            let state = SystemUiState::control_center(&ControlCenterInputs {
                audio_input: Some("Headset Microphone"),
                mic_muted,
                ..Default::default()
            });
            let SystemUiState::ControlCenter { entries, .. } = state else {
                panic!("control_center must build the panel");
            };
            entries
                .into_iter()
                .find(|entry| entry.kind == ControlKind::AudioInput)
                .expect("a named input device is an Input row")
                .label
        };

        let unmuted = input_label(Some(false));
        assert_eq!(unmuted, "\u{f130}  Input         Headset Microphone");
        // Never read is byte-identical to unmuted: no flag, no icon change.
        assert_eq!(input_label(None), unmuted);
        assert_eq!(
            input_label(Some(true)),
            "\u{f131}  Input         Headset Microphone"
        );
    }

    /// Monospace stand-in for the panel font: one unit per char so the icon
    /// zone is exactly one glyph wide after the TEXT_PAD cancel.
    fn mono(text: &str) -> f32 {
        text.chars().count() as f32 + 4.0
    }

    #[test]
    fn the_input_row_icon_toggles_mute_and_the_rest_opens_the_picker() {
        let icon_start = mono("") - 2.0;
        let unmuted_end = mono("\u{f130}") - 2.0;
        let muted_end = mono("\u{f131}") - 2.0;

        assert_eq!(
            audio_input_click_action(icon_start, mono, "\u{f130}"),
            AudioInputClick::ToggleMute,
            "the first pixel of the microphone glyph mutes"
        );
        assert_eq!(
            audio_input_click_action((icon_start + unmuted_end) * 0.5, mono, "\u{f130}"),
            AudioInputClick::ToggleMute,
            "never-read draws f130 and still mutes on the glyph"
        );
        assert_eq!(
            audio_input_click_action(icon_start, mono, "\u{f131}"),
            AudioInputClick::ToggleMute,
            "the muted glyph is still the mute zone"
        );
        assert_eq!(
            audio_input_click_action(unmuted_end, mono, "\u{f130}"),
            AudioInputClick::OpenPicker,
            "past the glyph opens the picker (exclusive end)"
        );
        assert_eq!(
            audio_input_click_action(muted_end, mono, "\u{f131}"),
            AudioInputClick::OpenPicker
        );
        assert_eq!(
            audio_input_click_action(0.0, mono, "\u{f130}"),
            AudioInputClick::OpenPicker,
            "the texture's left pad is not the glyph"
        );
        assert_eq!(
            audio_input_click_action(80.0, mono, "\u{f130}"),
            AudioInputClick::OpenPicker,
            "the label and device name open the picker"
        );
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                audio_input_click_action(x, mono, "\u{f131}"),
                AudioInputClick::OpenPicker,
                "non-finite x={x}"
            );
        }
    }

    #[test]
    fn a_destructive_session_row_runs_only_on_the_second_enter() {
        use crate::jwm::features::SessionAction;

        let mut menu = SystemUiState::SessionMenu {
            entries: vec![SessionAction::Lock, SessionAction::Shutdown],
            selected: 1,
            armed: false,
        };

        // First Enter arms and says so; nothing runs yet.
        assert_eq!(menu.activate_session_entry(), None);
        assert!(menu.overlay_parts().items[1].contains("Enter to confirm"));
        assert!(menu.overlay_parts().hint.contains("confirm"));

        // Second Enter runs it and disarms.
        assert_eq!(menu.activate_session_entry(), Some(SessionAction::Shutdown));
        assert!(!menu.overlay_parts().items[1].contains("confirm"));
    }

    #[test]
    fn a_recoverable_session_row_runs_immediately() {
        use crate::jwm::features::SessionAction;

        let mut menu = SystemUiState::SessionMenu {
            entries: vec![SessionAction::Lock, SessionAction::Suspend],
            selected: 1,
            armed: false,
        };
        assert_eq!(menu.activate_session_entry(), Some(SessionAction::Suspend));
    }

    #[test]
    fn moving_off_an_armed_session_row_cancels_the_confirmation() {
        use crate::jwm::features::SessionAction;

        let mut menu = SystemUiState::SessionMenu {
            entries: vec![SessionAction::Reboot, SessionAction::Shutdown],
            selected: 0,
            armed: false,
        };
        assert_eq!(menu.activate_session_entry(), None);
        menu.move_selection(1);
        menu.move_selection(-1);

        // Back on the same row, but disarmed: it must arm again, not run.
        assert!(!menu.overlay_parts().items[0].contains("confirm"));
        assert_eq!(menu.activate_session_entry(), None);
    }

    #[test]
    fn an_empty_session_menu_activates_nothing() {
        let mut menu = SystemUiState::SessionMenu {
            entries: Vec::new(),
            selected: 0,
            armed: false,
        };
        assert_eq!(menu.activate_session_entry(), None);
        menu.move_selection(1);
        assert!(menu.is_session_menu());
        assert_eq!(menu.panel_kind(), Some("session_menu"));
        assert_eq!(SystemUiState::Inactive.panel_kind(), None);
        assert_eq!(
            SystemUiState::info("T", vec!["a".into()]).panel_kind(),
            Some("keybindings")
        );
    }

    #[test]
    fn seek_scroll_jumps_to_the_ends_of_a_list() {
        let mut history = crate::jwm::features::ClipboardHistory::default();
        for i in 0..8 {
            history.record(&format!("row-{i}"), i as u64);
        }
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert!(panel.seek_scroll(1.0));
        assert_eq!(panel.selected_clipboard(), Some(7));
        assert!(panel.seek_scroll(0.0));
        assert_eq!(panel.selected_clipboard(), Some(0));
        assert!(!panel.seek_scroll(0.0));
        assert!(!panel.seek_scroll(f32::NAN));
        let mut empty = SystemUiState::Inactive;
        assert!(!empty.seek_scroll(0.5));
    }

    #[test]
    fn clipboard_clear_prompt_blocks_scrollbar_seek_and_keeps_the_filtered_selection() {
        let mut history = crate::jwm::features::ClipboardHistory::default();
        for index in 0..24 {
            let prefix = if index < 20 { "matching" } else { "hidden" };
            history.record(&format!("{prefix} entry {index}"), index as u64);
        }
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "matching".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        panel.move_selection(7);
        let selected = panel.selected_clipboard();
        let before = panel.overlay_parts();
        assert_eq!(before.scroll.as_ref().unwrap().total, 20);
        assert_eq!(before.scroll.as_ref().unwrap().visible, 14);
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::All));

        for position in [0.0, 0.5, 1.0] {
            assert!(!panel.seek_scroll(position));
            assert_eq!(panel.selected_clipboard(), selected);
            assert_eq!(panel.clipboard_query(), Some("matching"));
            assert!(panel.clipboard_clear_pending());
        }
        assert!(panel.cancel_clipboard_clear());
        let cancelled = panel.overlay_parts();
        assert_eq!(cancelled.query, before.query);
        assert_eq!(cancelled.selected, before.selected);
        assert_eq!(cancelled.items, before.items);
        assert_eq!(panel.selected_clipboard(), selected);
        assert_eq!(history.len(), 24);
        assert!(
            panel.seek_scroll(1.0),
            "the track works again after cancelling"
        );
    }

    #[test]
    fn a_search_query_can_be_cleared_for_replace() {
        let mut history = crate::jwm::features::ClipboardHistory::default();
        history.record("alpha", 1);
        history.record("beta", 2);
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.push_clipboard_query('a', &history);
        assert!(panel.has_search_query());
        panel.clear_clipboard_query(&history);
        assert!(!panel.has_search_query());
        assert_eq!(panel.clipboard_query(), Some(""));
    }

    #[test]
    fn a_wifi_profile_delete_runs_only_on_the_second_d() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);

        // First `d` arms and says so; nothing is deleted yet.
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        let parts = panel.overlay_parts();
        assert!(parts.items[0].contains("again to forget"));
        assert!(parts.hint.contains("confirm forget"));
        assert!(!parts.items[1].contains("forget"));

        // Second `d` on the same row hands the SSID to the worker and
        // disarms, mirroring the session menu's armed Enter.
        assert_eq!(
            panel.plan_wifi_forget(),
            ForgetPlan::Execute("Alpha".to_string())
        );
        assert!(!panel.overlay_parts().items[0].contains("again to forget"));
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
    }

    #[test]
    fn moving_off_an_armed_network_cancels_the_forget() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        panel.move_selection(1);
        panel.move_selection(-1);

        // Back on the same row, but disarmed: it must arm again, not delete.
        assert!(!panel.overlay_parts().items[0].contains("again to forget"));
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);

        // The jump and page movers disarm the same way.
        assert_eq!(
            panel.plan_wifi_forget(),
            ForgetPlan::Execute("Alpha".into())
        );
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        panel.jump_selection(true);
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        panel.page_selection(-1);
        assert!(
            !panel
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget"))
        );
    }

    #[test]
    fn pointer_selecting_another_row_cancels_the_forget() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        // The pointer's row indexes the rendered slice; with two rows it is
        // the row index itself.
        assert_eq!(panel.select_visible_row(1), Some(true));
        assert!(
            !panel
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget"))
        );
        // Clicking the row already selected changes nothing: the arm stands.
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        assert_eq!(panel.select_visible_row(1), Some(false));
        assert_eq!(
            panel.plan_wifi_forget(),
            ForgetPlan::Execute("Beta".to_string())
        );
    }

    #[test]
    fn a_scan_refresh_disarms_the_forget() {
        // The rows a refresh builds are new state: the network the confirm
        // named may be gone, so the armed press dies with the old rows.
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
        panel.set_wifi_networks(&[wifi("Beta", false), wifi("Alpha", false)]);
        assert!(
            !panel
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("again to forget"))
        );
        // The selection held on Alpha by key; a fresh `d` arms it again
        // rather than deleting.
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Armed);
    }

    #[test]
    fn an_empty_picker_arms_nothing() {
        let mut panel = SystemUiState::wifi_picker("Scanning\u{2026}");
        assert_eq!(panel.plan_wifi_forget(), ForgetPlan::Unavailable);
        let mut devices = SystemUiState::bluetooth_picker("Reading devices\u{2026}");
        assert_eq!(devices.plan_bluetooth_forget(), ForgetPlan::Unavailable);
    }

    fn wifi(ssid: &str, open: bool) -> crate::jwm::features::WifiNetwork {
        crate::jwm::features::WifiNetwork {
            ssid: ssid.to_string(),
            signal: 70,
            security: if open { String::new() } else { "WPA2".into() },
            in_use: false,
        }
    }

    #[test]
    fn a_refresh_holds_the_selection_on_the_same_row() {
        let mut panel = SystemUiState::wifi_picker("Scanning");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);
        panel.move_selection(1);
        assert_eq!(
            panel.selected_wifi().map(|(ssid, _)| ssid).as_deref(),
            Some("Beta")
        );

        // A rescan that reorders the list must not move the user's selection.
        panel.set_wifi_networks(&[
            wifi("Gamma", false),
            wifi("Beta", false),
            wifi("Alpha", false),
        ]);
        assert_eq!(
            panel.selected_wifi().map(|(ssid, _)| ssid).as_deref(),
            Some("Beta")
        );
    }

    #[test]
    fn a_refresh_that_drops_the_selected_row_falls_back_to_the_top() {
        let mut panel = SystemUiState::wifi_picker("Scanning");
        panel.set_wifi_networks(&[wifi("Alpha", false), wifi("Beta", false)]);
        panel.move_selection(1);

        panel.set_wifi_networks(&[wifi("Gamma", false)]);
        assert_eq!(
            panel.selected_wifi().map(|(ssid, _)| ssid).as_deref(),
            Some("Gamma")
        );
    }

    #[test]
    fn the_shared_renderer_scrolls_to_keep_the_selection_visible() {
        let mut panel = SystemUiState::wifi_picker("Scanning");
        let networks: Vec<_> = (0..30)
            .map(|i| wifi(&format!("net{i:02}"), false))
            .collect();
        panel.set_wifi_networks(&networks);
        for _ in 0..20 {
            panel.move_selection(1);
        }
        let parts = panel.overlay_parts();

        // The window follows the selection rather than showing the top.
        assert!(parts.items.iter().any(|row| row.contains("net20")));
        assert!(!parts.items.iter().any(|row| row.contains("net00")));
        // And the highlight points inside the window that was drawn.
        assert!(
            parts
                .selected
                .is_some_and(|index| index < parts.items.len())
        );
    }

    #[test]
    fn each_list_kind_keeps_its_own_title_and_hint() {
        assert!(
            SystemUiState::wifi_picker("")
                .overlay_parts()
                .title
                .contains("WI-FI")
        );
        assert!(
            SystemUiState::bluetooth_picker("")
                .overlay_parts()
                .hint
                .contains("connect/pair")
        );
        // The inbound window is only reachable if the key that arms it is
        // named somewhere the user will look.
        assert!(
            SystemUiState::bluetooth_picker("")
                .overlay_parts()
                .hint
                .contains("a  accept incoming")
        );
        // Same discoverability for the forget key, in both pickers it now
        // works in — keyboard `d` and its middle-click twin.
        assert!(
            SystemUiState::wifi_picker("")
                .overlay_parts()
                .hint
                .contains("d / middle-click  forget")
        );
        assert!(
            SystemUiState::bluetooth_picker("")
                .overlay_parts()
                .hint
                .contains("d / middle-click  forget")
        );
        assert!(
            SystemUiState::wallpaper_picker(&[], "", "/walls")
                .overlay_parts()
                .items[0]
                .contains("Astronomy Earth")
        );
    }

    #[test]
    fn wifi_text_fallback_keeps_security_and_connection_visible_without_icon_fonts() {
        let mut network = wifi("Cafe\u{1b}", false);
        network.in_use = true;
        assert_eq!(
            wifi_picker_row(&network, false),
            format!("Cafe  ·  {}%  ·  Secured  ·  Connected", network.signal)
        );
        assert_eq!(
            wifi_picker_row(&network, true),
            crate::jwm::features::connectivity::picker_row(&network)
        );
        assert!(wifi_picker_row(&wifi("Guest", true), false).ends_with("Open"));
    }

    #[test]
    fn a_late_wifi_scan_cannot_retarget_an_open_passphrase() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false)]);
        panel.prompt_wifi_passphrase();
        for ch in "dummy-secret".chars() {
            panel.push_char(ch);
        }
        // The old target disappeared during an already-running rescan.
        panel.set_wifi_networks(&[wifi("Beta", false)]);
        assert_eq!(panel.selected_wifi(), Some(("Alpha".into(), true)));
        assert!(panel.is_prompting_wifi_passphrase());
        assert!(panel.overlay_parts().title.contains("Alpha"));
        assert_eq!(
            panel.take_wifi_passphrase().as_deref(),
            Some("dummy-secret")
        );
        // Once the prompt is over a later scan may replace the old rows.
        panel.set_wifi_networks(&[wifi("Beta", false)]);
        assert_eq!(panel.selected_wifi(), Some(("Beta".into(), true)));
        assert_eq!(panel.take_wifi_passphrase(), None);
    }

    #[test]
    fn a_prompt_hides_the_row_highlight_and_masks_what_is_typed() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false)]);
        panel.prompt_wifi_passphrase();
        // Characters that cannot appear in the surrounding label, so the
        // assertion below really is about the mask.
        panel.push_char('x');
        panel.push_char('q');
        let parts = panel.overlay_parts();

        assert!(parts.selected.is_none(), "no row highlight while prompting");
        assert!(
            parts.title.contains("Alpha"),
            "the prompt names the network"
        );
        assert_eq!(parts.query.as_deref(), Some("••"));
        assert!(parts.items.is_empty() && parts.scroll.is_none());
        assert!(panel.search_query().is_none() && panel.search_prompt().is_none());
        assert!(!panel.overlay_text().contains("xq"));
        assert!(!format!("{panel:?}").contains("xq"));
        assert_eq!(panel.clone().take_wifi_passphrase().as_deref(), Some(""));

        assert_eq!(panel.take_wifi_passphrase().as_deref(), Some("xq"));
    }

    /// The picker's row key is the SSID byte-exact, because it is what
    /// `nmcli` is handed rather than a label — and the passphrase prompt
    /// draws that key. So the strip has to happen here too, at the paint
    /// boundary, exactly as `picker_row` does it, while the stored key stays
    /// intact: a stripped join key reaches a different network, or none.
    #[test]
    fn the_passphrase_prompt_names_the_network_without_its_control_bytes() {
        let raw = "Cafe\u{1b}[31mWiFi\u{7}";
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi(raw, false)]);
        panel.prompt_wifi_passphrase();

        let parts = panel.overlay_parts();
        let prompt = &parts.title;
        assert!(
            prompt.contains("Cafe[31mWiFi"),
            "the prompt still names the network: {prompt}"
        );
        assert!(
            !prompt.chars().any(char::is_control),
            "an access point's control bytes reached the screen: {parts:?}"
        );
        assert_eq!(
            panel.selected_wifi().map(|(ssid, _)| ssid).as_deref(),
            Some(raw),
            "the join key itself stays byte-exact"
        );
    }

    #[test]
    fn a_prompt_subject_with_nothing_drawable_left_falls_back_to_the_generic_word() {
        assert_eq!(passphrase_prompt_subject(Some("Alpha")), "Alpha");
        assert_eq!(passphrase_prompt_subject(Some("Ca\u{1b}fe")), "Cafe");
        // An SSID that is nothing but control bytes survives the scan parser
        // (it is not empty and `trim` leaves it alone), but there is nothing
        // of it left to draw.
        assert_eq!(passphrase_prompt_subject(Some("\u{1b}\u{7}")), "network");
        assert_eq!(passphrase_prompt_subject(None), "network");
    }

    #[test]
    fn cancelling_a_prompt_keeps_the_list() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", false)]);
        panel.prompt_wifi_passphrase();

        assert!(panel.cancel_wifi_passphrase());
        assert!(!panel.is_prompting_wifi_passphrase());
        assert!(panel.is_wifi_picker(), "the picker stays open");
        // Nothing to cancel the second time.
        assert!(!panel.cancel_wifi_passphrase());
    }

    fn bluetooth_panel() -> SystemUiState {
        let mut panel = SystemUiState::bluetooth_picker("");
        panel.set_bluetooth_devices(&[crate::jwm::features::BluetoothDevice {
            address: "5C:FB:7C:1A:2B:3C".to_string(),
            name: "WH-1000XM4".to_string(),
            connected: false,
            paired: false,
            rssi: None,
            battery: None,
        }]);
        panel
    }

    #[test]
    fn the_bluetooth_row_data_carries_action_and_name() {
        let panel = bluetooth_panel();
        assert_eq!(
            panel.selected_bluetooth(),
            Some((
                "5C:FB:7C:1A:2B:3C".to_string(),
                "WH-1000XM4".to_string(),
                "pair"
            ))
        );
    }

    fn bt_device(
        address: &str,
        name: &str,
        connected: bool,
        paired: bool,
    ) -> crate::jwm::features::BluetoothDevice {
        crate::jwm::features::BluetoothDevice {
            address: address.to_string(),
            name: name.to_string(),
            connected,
            paired,
            rssi: None,
            battery: None,
        }
    }

    #[test]
    fn a_bonded_device_forgets_only_on_the_second_d() {
        let mut panel = SystemUiState::bluetooth_picker("");
        panel.set_bluetooth_devices(&[bt_device("5C:FB:7C:1A:2B:3C", "WH-1000XM4", false, true)]);

        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Armed);
        let parts = panel.overlay_parts();
        assert!(parts.items[0].contains("again to forget"));
        assert!(parts.hint.contains("confirm forget"));

        assert_eq!(
            panel.plan_bluetooth_forget(),
            ForgetPlan::Execute("5C:FB:7C:1A:2B:3C".to_string())
        );
        assert!(!panel.overlay_parts().items[0].contains("again to forget"));
    }

    #[test]
    fn the_connected_device_is_bonded_enough_to_forget() {
        // Forgetting the device in use drops the bond and the connection
        // with it — allowed, and the re-read shows both gone. Its action is
        // `disconnect`, which is not `pair`, so the row arms.
        let mut panel = SystemUiState::bluetooth_picker("");
        panel.set_bluetooth_devices(&[bt_device("5C:FB:7C:1A:2B:3C", "WH-1000XM4", true, true)]);
        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Armed);
        assert_eq!(
            panel.plan_bluetooth_forget(),
            ForgetPlan::Execute("5C:FB:7C:1A:2B:3C".to_string())
        );
    }

    #[test]
    fn an_unpaired_device_has_nothing_to_forget() {
        // A discovery row names no bond: `d` refuses rather than arming a
        // removal whose beacon would be back on the next scan.
        let mut panel = bluetooth_panel();
        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Unavailable);
        assert!(!panel.overlay_parts().items[0].contains("again to forget"));
        // And it never armed: a second press is the same refusal, not a
        // delete.
        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Unavailable);
    }

    #[test]
    fn moving_off_an_armed_device_cancels_the_forget() {
        let mut panel = SystemUiState::bluetooth_picker("");
        panel.set_bluetooth_devices(&[
            bt_device("5C:FB:7C:1A:2B:3C", "WH-1000XM4", false, true),
            bt_device("7C:10:C9:AA:BB:CC", "Magic Keyboard", false, true),
        ]);
        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Armed);
        panel.move_selection(1);
        panel.move_selection(-1);

        // Back on the same row, but disarmed: it must arm again, not remove.
        assert!(!panel.overlay_parts().items[0].contains("again to forget"));
        assert_eq!(panel.plan_bluetooth_forget(), ForgetPlan::Armed);
    }

    #[test]
    fn a_pairing_pin_prompt_masks_input_and_names_the_device() {
        let mut panel = bluetooth_panel();
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Pin,
            "WH-1000XM4",
        );
        panel.push_char('4');
        panel.push_char('2');
        let parts = panel.overlay_parts();

        assert!(parts.selected.is_none());
        let prompt = parts.items.last().expect("prompt row");
        assert!(prompt.contains("PIN for WH-1000XM4"));
        assert!(prompt.contains("**"));
        assert!(!prompt.contains("42"), "the PIN itself is never drawn");
        assert!(parts.hint.contains("submit"));

        assert_eq!(panel.pairing_pin(), Some("42"));
        assert_eq!(panel.take_pairing_pin().as_deref(), Some("42"));
        assert!(panel.pairing_prompt().is_none());
    }

    #[test]
    fn a_confirm_prompt_shows_the_passkey_and_its_keys() {
        let mut panel = bluetooth_panel();
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Confirm { passkey: 42 },
            "WH-1000XM4",
        );
        let parts = panel.overlay_parts();

        let prompt = parts.items.last().expect("prompt row");
        assert_eq!(
            prompt.trim(),
            "\u{f293}  Confirm passkey 000042 on 'WH-1000XM4'?"
        );
        assert!(parts.hint.contains("confirm"));
        assert!(parts.hint.contains("reject"));
        // A confirm prompt has no editable buffer: typing must not panic or
        // grow one.
        panel.push_char('y');
        assert!(matches!(
            panel.pairing_prompt(),
            Some(PromptKind::Confirm { passkey: 42, .. })
        ));
    }

    #[test]
    fn a_display_prompt_shows_the_code_without_taking_input() {
        let mut panel = bluetooth_panel();
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Display {
                code: "1234".to_string(),
            },
            "WH-1000XM4",
        );
        let parts = panel.overlay_parts();

        assert_eq!(
            parts.items.last().expect("prompt row").trim(),
            "\u{f293}  Enter 1234 on 'WH-1000XM4'"
        );
        assert!(parts.hint.contains("cancel pairing"));
    }

    #[test]
    fn cancelling_a_pairing_prompt_keeps_the_picker() {
        let mut panel = bluetooth_panel();
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Pin,
            "WH-1000XM4",
        );
        panel.push_char('1');

        assert!(panel.cancel_pairing_prompt());
        assert!(panel.pairing_prompt().is_none());
        assert!(panel.is_bluetooth_picker());
        assert!(!panel.cancel_pairing_prompt(), "nothing left to cancel");
        // The Wi-Fi prompt API must not eat a pairing prompt.
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Confirm { passkey: 1 },
            "WH-1000XM4",
        );
        assert!(!panel.cancel_wifi_passphrase());
        assert!(panel.pairing_prompt().is_some());
    }

    #[test]
    fn pairing_prompts_only_open_on_the_bluetooth_picker() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Pin,
            "WH-1000XM4",
        );
        assert!(panel.pairing_prompt().is_none());
        assert!(!panel.is_prompting());
    }

    #[test]
    fn every_glyph_stays_in_the_widely_available_range_with_pairing_prompts() {
        let mut panel = bluetooth_panel();
        for prompt in [
            crate::jwm::features::pairing::PairingPrompt::Pin,
            crate::jwm::features::pairing::PairingPrompt::Confirm { passkey: 123_456 },
            crate::jwm::features::pairing::PairingPrompt::Display {
                code: "1234".to_string(),
            },
            crate::jwm::features::pairing::PairingPrompt::Authorize { service: None },
            crate::jwm::features::pairing::PairingPrompt::Authorize {
                service: Some("Audio sink".to_string()),
            },
        ] {
            panel.prompt_bluetooth_pairing(&prompt, "WH-1000XM4");
            let parts = panel.overlay_parts();
            for ch in parts
                .items
                .iter()
                .chain(std::iter::once(&parts.hint))
                .flat_map(|row| row.chars())
                .filter(|ch| ('\u{f000}'..'\u{f900}').contains(ch))
            {
                assert!(
                    (ch as u32) < 0xf600,
                    "{ch:?} (U+{:04X}) is outside the FontAwesome-4 range",
                    ch as u32
                );
            }
        }
    }

    #[test]
    fn an_authorization_prompt_says_which_grant_it_is_asking_for() {
        let mut panel = bluetooth_panel();
        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Authorize { service: None },
            "MX Master 3S",
        );
        let parts = panel.overlay_parts();
        assert!(
            parts
                .items
                .iter()
                .any(|row| row.contains("Allow 'MX Master 3S' to pair?")),
            "{:?}",
            parts.items
        );
        // Same keys as the numeric comparison, different words: this one is
        // not confirming a code, it is granting access. `n` and `Esc` are
        // named apart because they do different things — `n` refuses this one
        // request and leaves the window armed, `Esc` closes the window — so
        // the hint must not equate them the way the doc used to.
        assert_eq!(
            parts.hint,
            "y/Enter  allow    n  refuse    Esc  close window"
        );
        // Built at runtime so this parity check cannot match its own literal.
        let equated = format!("n{}Esc", "/");
        assert!(
            !parts.hint.contains(equated.as_str()),
            "the hint must not equate `n` with `Esc`: {}",
            parts.hint
        );

        panel.prompt_bluetooth_pairing(
            &crate::jwm::features::pairing::PairingPrompt::Authorize {
                service: Some("Audio sink".to_string()),
            },
            "MX Master 3S",
        );
        assert!(
            panel
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("Allow 'MX Master 3S' to use Audio sink?"))
        );

        // It is a pairing prompt for every purpose the panel cares about —
        // it carries no secret, and Esc cancels it like any other.
        assert!(
            panel
                .pairing_prompt()
                .is_some_and(crate::jwm::features::system_ui::PromptKind::is_yes_no)
        );
        assert!(panel.cancel_pairing_prompt());
        assert!(panel.pairing_prompt().is_none());
        assert!(panel.is_bluetooth_picker());
    }

    #[test]
    fn shell_hub_compact_window_keeps_painted_rows_and_pointer_targets_aligned() {
        let entries = [
            ControlKind::NightLight,
            ControlKind::DoNotDisturb,
            ControlKind::Caffeine,
            ControlKind::Volume,
            ControlKind::Brightness,
            ControlKind::BarPosition,
            ControlKind::Cpu,
            ControlKind::Memory,
            ControlKind::LockScreen,
            ControlKind::Session,
        ]
        .map(|kind| ControlEntry::simple(kind, 50, false));
        let (all, _, _) = shell_hub_rows(&entries, 0, false, usize::MAX);
        let mut expected = Vec::new();
        let mut next = 0;
        for row in &all {
            if row.trim_start().starts_with('\u{2500}') {
                expected.push(None);
            } else {
                expected.push(Some(next));
                next += 1;
            }
        }
        for limit in [0, 1, 3, 8, SHELL_HUB_VISIBLE_LINES, usize::MAX] {
            for selected in 0..entries.len() {
                let (items, selected_visual, scroll) =
                    shell_hub_rows(&entries, selected, false, limit);
                let scroll = scroll.unwrap();
                assert_eq!(items.len(), scroll.visible);
                assert_eq!(
                    &items[..],
                    &all[scroll.first..scroll.first + scroll.visible]
                );
                let picked = |row| shell_hub_entry_at_visible_row(&entries, selected, row, limit);
                assert_eq!(picked(selected_visual.unwrap()), Some(selected));
                for row in 0..items.len() {
                    assert_eq!(picked(row), expected[scroll.first + row]);
                }
                assert_eq!(picked(items.len()), None);
                assert_eq!(picked(usize::MAX), None);
            }
        }
        assert_eq!(shell_hub_window(0, 0, 0), 0..0);
    }

    #[test]
    fn compact_shell_hub_prioritizes_keys_without_changing_rows() {
        let mut panel = SystemUiState::ControlCenter {
            entries: vec![
                ControlEntry::simple(ControlKind::Volume, 50, false),
                ControlEntry::simple(ControlKind::BarPadding, 5, false),
            ],
            selected: 0,
            armed: false,
            shell_hub: true,
            visible_lines: SHELL_HUB_VISIBLE_LINES,
            grid: None,
            search: None,
            launcher_return: None,
        };

        let wide = panel.overlay_parts();
        let compact = panel.overlay_parts_with_compact_shell_hub(true);
        assert!(wide.hint.starts_with("U music"));
        assert_eq!(compact.hint, "Up/Down   Enter select   Esc close");
        assert_eq!(wide.items, compact.items);
        assert_eq!(wide.selected, compact.selected);

        if let SystemUiState::ControlCenter { selected, .. } = &mut panel {
            *selected = 1;
        }
        assert!(panel.overlay_parts().hint.contains("Saved automatically"));
        assert_eq!(
            panel.overlay_parts_with_compact_shell_hub(true).hint,
            "Left/Right or wheel   Enter next   Esc"
        );

        if let SystemUiState::ControlCenter { armed, .. } = &mut panel {
            *armed = true;
        }
        assert_eq!(
            panel.overlay_parts_with_compact_shell_hub(true).hint,
            panel.overlay_parts().hint
        );
    }

    #[test]
    fn pointer_rows_skip_shell_headings() {
        let mut panel = SystemUiState::ControlCenter {
            entries: vec![
                ControlEntry::simple(ControlKind::Volume, 50, false),
                ControlEntry::simple(ControlKind::Battery, 80, false),
            ],
            selected: 0,
            armed: false,
            shell_hub: true,
            visible_lines: SHELL_HUB_VISIBLE_LINES,
            grid: None,
            search: None,
            launcher_return: None,
        };

        // SOUND & DISPLAY heading, Volume, SYSTEM heading, Battery.
        assert_eq!(panel.visible_row_target(0), None);
        assert_eq!(panel.visible_row_target(1), Some(0));
        assert_eq!(panel.visible_row_target(2), None);
        assert_eq!(panel.visible_row_target(3), Some(1));
        assert_eq!(panel.select_visible_row(3), Some(true));
        assert_eq!(panel.selected_control(), Some(ControlKind::Battery));
    }

    #[test]
    fn the_action_strip_is_not_a_row_but_has_a_pointer_mapping() {
        use crate::jwm::features::notifications::NotificationAction;

        let row = |id: u32, actions: Vec<NotificationAction>| ListRow {
            key: id.to_string(),
            text: format!("notification {id}"),
            data: RowData::Notification {
                id,
                sender: None,
                actions,
                cursor: 0,
            },
        };
        let mut panel = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows: vec![
                row(
                    1,
                    vec![NotificationAction {
                        key: "open".into(),
                        label: "Open".into(),
                    }],
                ),
                row(2, Vec::new()),
                row(3, Vec::new()),
            ],
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 0,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: String::new(),
        };

        // Row selection keeps skipping the strip's line — the pill, a scroll
        // and a press the chips did not claim all treat it as not-a-row...
        assert_eq!(panel.visible_row_target(0), Some(0));
        assert_eq!(panel.visible_row_target(1), None, "the action strip");
        assert_eq!(panel.visible_row_target(2), Some(1));
        // ...while the pointer mapping names it the strip: the line under
        // the selected row, drawn for as long as that row offers actions.
        assert_eq!(panel.notification_strip_visible_row(), Some(1));

        // A prompt owns every line of the panel, the strip's included.
        if let SystemUiState::ListPanel { prompt, .. } = &mut panel {
            *prompt = Some(PromptKind::Passphrase(Default::default()));
        }
        assert_eq!(panel.notification_strip_visible_row(), None);
        if let SystemUiState::ListPanel { prompt, .. } = &mut panel {
            *prompt = None;
        }

        // Selecting a row without actions draws no strip; outside the
        // notification center there is never one.
        assert_eq!(panel.select_visible_row(2), Some(true));
        assert_eq!(panel.selected_notification().unwrap().0, 2);
        assert_eq!(panel.notification_strip_visible_row(), None);
        assert_eq!(SystemUiState::lock().notification_strip_visible_row(), None);
    }

    #[test]
    fn the_strips_visible_row_tracks_the_selection_through_the_scroll_window() {
        use crate::jwm::features::notifications::NotificationAction;

        let rows: Vec<ListRow> = (1u32..=16)
            .map(|id| ListRow {
                key: id.to_string(),
                text: format!("notification {id}"),
                data: RowData::Notification {
                    id,
                    sender: None,
                    actions: vec![NotificationAction {
                        key: "open".into(),
                        label: "Open".into(),
                    }],
                    cursor: 0,
                },
            })
            .collect();
        let mut panel = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows,
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 15,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: String::new(),
        };

        // The window shows 14 rows, here 2..=15, so the strip is line 14:
        // past the last row's line, exactly where `overlay_parts` inserts it.
        assert_eq!(panel.notification_strip_visible_row(), Some(14));
        assert_eq!(panel.visible_row_target(13), Some(15));
        assert_eq!(panel.visible_row_target(14), None, "the action strip");

        // Back at the top of the list the strip is line 1 again.
        panel.move_selection(-15);
        assert_eq!(panel.notification_strip_visible_row(), Some(1));
    }

    #[test]
    fn a_secret_prompt_has_no_pointer_selectable_rows() {
        let mut panel = SystemUiState::wifi_picker("");
        panel.set_wifi_networks(&[wifi("Alpha", true)]);
        panel.prompt_wifi_passphrase();

        assert_eq!(panel.visible_row_target(0), None);
        assert_eq!(panel.visible_row_target(2), None);
    }

    #[test]
    fn a_list_panel_answers_only_to_its_own_kind() {
        let panel = SystemUiState::wifi_picker("");
        assert!(panel.is_wifi_picker());
        assert!(!panel.is_bluetooth_picker());
        assert!(!panel.is_notification_center());
        assert!(!panel.is_wallpaper_picker());
        assert!(!panel.is_theme_picker());
        assert!(panel.selected_bluetooth().is_none());
        assert!(panel.selected_wallpaper().is_none());
        assert!(panel.selected_theme().is_none());
        assert!(panel.selected_notification().is_none());
    }

    /// A history with `copies` recorded in order, so the last one sits at
    /// history position 0.
    fn clipboard_history(copies: &[&str]) -> crate::jwm::features::ClipboardHistory {
        let mut history = crate::jwm::features::ClipboardHistory::new();
        for (index, text) in copies.iter().enumerate() {
            history.record(text, index as u64);
        }
        history
    }

    #[test]
    fn clipboard_review_keeps_paste_order_and_never_retargets_a_removed_mark() {
        let mut history = clipboard_history(&["one", "two", "three"]);
        assert!(history.toggle_pin(2).unwrap());
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.toggle_clipboard_mark(&history);
        panel.move_selection(1);
        panel.toggle_clipboard_mark(&history);
        assert!(panel.search_prompt().unwrap().contains("is:marked"));
        for ch in "状态：已标记".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        panel.reverse_clipboard_marks();
        let mut items = panel.overlay_parts().items;
        panel.number_clipboard_marks(&mut items);
        assert_eq!(items.len(), 2);
        assert!(items[0].starts_with("#2") && items[0].ends_with("one"));
        assert!(items[1].starts_with("#1") && items[1].ends_with("three"));
        assert_eq!(panel.selected_clipboard(), Some(2));
        assert!(history.record("one", 4));
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), Some(0));
        panel.toggle_clipboard_mark(&history);
        assert_eq!(panel.selected_clipboard(), None);
        assert_eq!(panel.clipboard_details().len(), 1);
        panel.toggle_clipboard_mark(&history);
        assert_eq!(
            panel.clipboard_marks().unwrap().joined(&history).unwrap(),
            "three"
        );
        assert!(history.remove(1));
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_details().is_empty());
        assert!(panel.clipboard_marks().is_none());
        assert_eq!(panel.selected_clipboard(), None);
    }

    #[test]
    fn clipboard_unmarked_rows_follow_toggles_and_preserve_the_bulk_copy_on_overflow() {
        let log = "x".repeat(super::super::clipboard::MAX_TEXT_BYTES);
        let history = clipboard_history(&[&log, "small"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "type:text -is:marked".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        panel.toggle_clipboard_mark(&history);
        assert_eq!(panel.selected_clipboard(), None);
        assert_eq!(panel.clipboard_details().len(), 1);
        panel.mark_filtered_clipboard_text(&history);
        assert_eq!(
            panel.clipboard_marks().unwrap().joined(&history).unwrap(),
            "small"
        );
        assert_eq!(panel.clipboard_details().len(), 1);
        assert!(
            panel
                .overlay_parts()
                .items
                .last()
                .unwrap()
                .contains("256 KiB")
        );
        assert!(panel.cancel_clipboard_marks(&history));
        assert_eq!(panel.clipboard_details().len(), 2);
        assert_eq!(panel.selected_clipboard(), None);
    }

    #[test]
    fn the_bulk_mark_hint_depends_on_matching_text_even_when_an_image_is_highlighted() {
        let mut history = clipboard_history(&["one"]);
        assert!(history.record_png(b"\x89PNG\r\n\x1a\n", 2));
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert_eq!(panel.selected_clipboard(), Some(0));
        assert!(panel.has_filtered_clipboard_text(&history));
        panel.mark_filtered_clipboard_text(&history);
        assert_eq!(
            panel.clipboard_marks().unwrap().joined(&history).unwrap(),
            "one"
        );
        for ch in "type:image".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.selected_clipboard(), Some(0));
        assert!(!panel.has_filtered_clipboard_text(&history));
        panel.mark_filtered_clipboard_text(&history);
        assert_eq!(panel.clipboard_marks().unwrap().len(), 1);
    }

    #[test]
    fn marking_all_uses_pins_first_across_pages_and_respects_clear_confirmation() {
        let mut history = clipboard_history(&["first"]);
        for i in 1..30 {
            assert!(history.record(&format!("copy {i}"), i));
        }
        assert!(history.toggle_pin(29).unwrap());
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::All));
        panel.mark_filtered_clipboard_text(&history);
        assert!(panel.cancel_clipboard_clear());
        assert!(panel.clipboard_marks().is_none());
        panel.mark_filtered_clipboard_text(&history);
        let marks = panel.clipboard_marks().unwrap();
        assert_eq!(marks.len(), 30);
        let joined = marks.joined(&history).unwrap();
        assert!(joined.starts_with("first\ncopy 29\n"));
        assert!(joined.ends_with("\ncopy 1"));
    }

    #[test]
    fn losing_part_of_a_clipboard_selection_warns_before_copying_the_remainder() {
        let mut history = clipboard_history(&["one", "two", "three"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.toggle_clipboard_mark(&history);
        panel.move_selection(1);
        panel.toggle_clipboard_mark(&history);
        history.remove(0);
        panel.refresh_clipboard(&history);
        assert_eq!(panel.clipboard_marks().unwrap().len(), 1);
        assert!(
            matches!(&panel,SystemUiState::ListPanel{message,..} if message=="Selection changed · 1 remaining")
        );
    }

    #[test]
    fn losing_the_final_clipboard_mark_never_redirects_enter_to_another_row() {
        let mut history = clipboard_history(&["one", "two", "three"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.toggle_clipboard_mark(&history);
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(1));
        history.remove(0);
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_marks().is_none());
        assert!(panel.selected_clipboard().is_none());
        assert!(panel.clipboard_detail(&history).is_none());
        panel.move_selection(1);
        assert!(panel.selected_clipboard().is_some());
    }

    #[test]
    fn the_clipboard_filter_narrows_rows_but_keeps_history_positions() {
        let history = clipboard_history(&[
            "https://example.com/docs",
            "sudo apt install",
            "John <john@example.com>",
        ]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert_eq!(panel.selected_clipboard(), Some(0));

        for ch in "example".chars() {
            panel.push_clipboard_query(ch, &history);
        }

        // The matching rows still name their place in the history — 1 and 3,
        // not renumbered 1 and 2 — so acting on the filtered selection needs
        // no translation.
        let SystemUiState::ListPanel { rows, .. } = &panel else {
            panic!("the clipboard picker is a list panel");
        };
        assert!(matches!(rows[0].data, RowData::Clipboard { index: 0, .. }));
        assert!(matches!(rows[1].data, RowData::Clipboard { index: 2, .. }));
        assert_ne!(rows[0].key, rows[1].key);
        assert_eq!(rows[0].text, "\u{f0ea}  John <john@example.com>");
        assert_eq!(rows[1].text, "\u{f0c1}  https://example.com/docs");
        assert_eq!(
            panel.clipboard_details(),
            ["1  ·  23 chars", "3  ·  24 chars"]
        );

        assert_eq!(panel.selected_clipboard(), Some(0));
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(2));
    }

    #[test]
    fn clipboard_details_follow_the_visible_copies_and_fractional_guard() {
        let names: Vec<_> = (0..24).map(|i| format!("Entry {i:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(String::as_str).collect();
        let history = clipboard_history(&borrowed);
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert_eq!(panel.scroll_list(4.25), Some(true));
        panel.set_clipboard_message("Status");
        let parts = panel.overlay_parts();
        let details = panel.clipboard_details();
        assert_eq!(details.len(), 15);
        assert_eq!(parts.items.len(), details.len() + 2);
        for (i, detail) in details.iter().enumerate() {
            assert_eq!(parts.items[i], format!("\u{f0ea}  Entry {:02}", 19 - i));
            assert_eq!(detail, &format!("{}  ·  8 chars", i + 5));
        }

        // The confirmation suspends pointer scrolling. Its question and
        // blank separator must not get details from the old viewport.
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::All));
        let parts = panel.overlay_parts();
        let details = panel.clipboard_details();
        assert_eq!(parts.items[0], "\u{f0ea}  Entry 23");
        assert_eq!(details[0], "1  ·  8 chars");
        assert_eq!(details.len(), 14);
        assert_eq!(parts.items.len(), details.len() + 2);
        assert!(!parts.hint.contains("Ctrl+Tab"));
        assert!(panel.cancel_clipboard_clear());
        assert_eq!(panel.clipboard_details()[0], "5  ·  8 chars");
        panel.push_clipboard_query('z', &history);
        assert!(panel.clipboard_details().is_empty());
        assert!(
            SystemUiState::wifi_picker("")
                .clipboard_details()
                .is_empty()
        );
    }

    #[test]
    fn clipboard_details_keep_pins_and_counts_out_of_the_preview() {
        let mut history = clipboard_history(&["A\nB\nC\n", "界", "Pinned  ·  1"]);
        history.toggle_pin(2).unwrap();
        let panel = SystemUiState::clipboard_picker(&history);
        assert_eq!(
            panel.overlay_parts().items,
            ["\u{f08d}  A B C", "\u{f0ea}  Pinned · 1", "\u{f0ea}  界"]
        );
        assert_eq!(
            panel.clipboard_details(),
            ["Pinned  ·  3  ·  3 lines", "1  ·  12 chars", "2  ·  1 char"]
        );
        assert_eq!(panel.selected_clipboard(), Some(2));
    }

    #[test]
    fn clipboard_link_search_shows_the_matching_tail_and_preserves_copy_identity() {
        let first = format!("https://example.com/{}/Guide-Alpha", "x".repeat(90));
        let second = format!("https://example.com/{}/Guide-Beta", "x".repeat(90));
        let mut history = clipboard_history(&[&first, "Guide other", &second]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert!(panel.search_prompt().unwrap().contains("type:link"));
        for ch in "类型：链接 guide".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        let rows = panel.overlay_parts().items;
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("Guide-Beta"));
        assert!(rows[1].contains("Guide-Alpha"));
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(2));
        history.record("another item", 4);
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), Some(3));
        panel.clear_clipboard_query(&history);
        assert_eq!(panel.selected_clipboard(), Some(3));
        assert!(panel.overlay_parts().items[3].contains("https://example.com/"));
    }

    #[test]
    fn clipboard_unpin_under_a_filter_does_not_select_another_copy() {
        let mut history = clipboard_history(&["first", "second", "third"]);
        for index in 0..3 {
            history.toggle_pin(index).unwrap();
        }
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "is:pinned type:text".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.selected_clipboard(), Some(0));
        history.toggle_pin(0).unwrap();
        panel.refresh_clipboard(&history);
        assert_eq!(panel.overlay_parts().items.len(), 2);
        assert_eq!(panel.overlay_parts().selected, None);
        assert!(panel.overlay_parts().hint.contains("select a copy"));
        assert!(!panel.overlay_parts().hint.contains("Enter copy"));
        assert_eq!(panel.selected_clipboard(), None);
        history.record("fourth", 5);
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), None);
        panel.move_selection(-1);
        assert_eq!(panel.selected_clipboard(), Some(3));
        history.toggle_pin(3).unwrap();
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), None);
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(2));
        history.toggle_pin(2).unwrap();
        panel.refresh_clipboard(&history);
        history.toggle_pin(0).unwrap();
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), None);
        panel.clear_clipboard_query(&history);
        assert_eq!(panel.selected_clipboard(), Some(0));
    }

    #[test]
    fn clipboard_panel_applies_one_unicode_query_to_the_whole_history() {
        let history = clipboard_history(&["RÉSUMÉ.md", "meeting notes", "résumé final.pdf"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "RÉSUMÉ".chars() {
            panel.push_clipboard_query(ch, &history);
        }

        let SystemUiState::ListPanel { rows, .. } = &panel else {
            panic!("the clipboard picker is a list panel");
        };
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0].data, RowData::Clipboard { index: 0, .. }));
        assert!(matches!(rows[1].data, RowData::Clipboard { index: 2, .. }));
    }

    #[test]
    fn the_selection_holds_on_an_entry_that_still_matches_the_filter() {
        let history = clipboard_history(&["alpha", "beta", "alphabet soup"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        // "alpha" is history position 2, the last row.
        panel.move_selection(2);
        assert_eq!(panel.selected_clipboard(), Some(2));

        for ch in "alph".chars() {
            panel.push_clipboard_query(ch, &history);
        }

        // "alphabet soup" (0) and "alpha" (2) both match; the selection
        // stayed on "alpha" rather than snapping back to the top.
        assert_eq!(panel.selected_clipboard(), Some(2));
    }

    #[test]
    fn the_clipboard_picker_registers_png_row_icons_in_memory() {
        use crate::jwm::features::clipboard::ClipboardHistory;

        let mut history = ClipboardHistory::new();
        history.record("plain text", 1_000);
        let png = {
            // Minimal IHDR-bearing PNG the history accepts.
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
            bytes.extend_from_slice(&13u32.to_be_bytes());
            bytes.extend_from_slice(b"IHDR");
            bytes.extend_from_slice(&8u32.to_be_bytes());
            bytes.extend_from_slice(&8u32.to_be_bytes());
            bytes.resize(24, 0);
            bytes
        };
        assert!(history.record_png(&png, 2_000));

        let panel = SystemUiState::clipboard_picker(&history);
        let SystemUiState::ListPanel {
            rows, row_icons, ..
        } = &panel
        else {
            panic!("clipboard picker is a list panel");
        };
        assert_eq!(row_icons.len(), rows.len());
        // Newest first: PNG then text.
        assert!(
            row_icons[0]
                .as_deref()
                .is_some_and(|key| key.starts_with("jwm-mem:")),
            "PNG rows register a memory icon key, not a path"
        );
        assert!(row_icons[1].is_none(), "text rows stay without icons");
        let parts = panel.overlay_parts();
        assert!(
            parts.icons.as_ref().is_some_and(|icons| {
                icons.len() == parts.items.len() && icons.iter().any(Option::is_some)
            }),
            "the overlay band carries the clipboard PNG thumbnail keys"
        );
    }

    #[test]
    fn backspace_widens_the_filter_and_stops_at_empty() {
        let history = clipboard_history(&["alpha", "beta", "alphabet soup"]);
        let mut panel = SystemUiState::clipboard_picker(&history);

        for ch in "alph".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.clipboard_query(), Some("alph"));
        for _ in 0..4 {
            panel.pop_clipboard_query(&history);
        }
        assert_eq!(panel.clipboard_query(), Some(""));
        assert_eq!(panel.selected_clipboard(), Some(0));

        // Backspace on an empty query is a no-op: the rows are not rebuilt
        // and the selection does not move.
        panel.move_selection(1);
        panel.pop_clipboard_query(&history);
        assert_eq!(panel.selected_clipboard(), Some(1));

        // Nothing to type into: other panels have no query at all.
        assert_eq!(SystemUiState::wifi_picker("").clipboard_query(), None);
    }

    #[test]
    fn a_history_refresh_reapplies_the_filter() {
        let mut history = clipboard_history(&["alpha", "beta"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        panel.push_clipboard_query('z', &history);
        assert_eq!(panel.selected_clipboard(), None, "nothing matches yet");

        // A copy that arrives while the picker is filtered still has to pass
        // the filter before it appears.
        history.record("zulu time", 2);
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), Some(0));
        assert_eq!(
            panel
                .selected_clipboard()
                .and_then(|index| match history.get(index)? {
                    crate::jwm::features::ClipboardEntry::Text { text, .. } => Some(text.as_str()),
                    crate::jwm::features::ClipboardEntry::Png { .. } => None,
                }),
            Some("zulu time")
        );
    }

    #[test]
    fn a_filter_that_matches_nothing_says_so_instead_of_claiming_empty() {
        let history = clipboard_history(&["alpha", "beta"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "zzz".chars() {
            panel.push_clipboard_query(ch, &history);
        }

        let parts = panel.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("zzz"));
        assert_eq!(parts.items, vec!["  No matching entries".to_string()]);
        assert_eq!(parts.selected, None);
        assert!(parts.hint.contains("Ctrl+U clear filter"));
        assert!(parts.hint.contains("Ctrl+Tab next filter"));
        assert!(!parts.hint.contains("Ctrl+P"));
    }

    #[test]
    fn clipboard_scope_tracks_typed_fields_empty_results_and_clear_confirmation() {
        use ClipboardScope::{All, Images, Links, Text};
        let history = clipboard_history(&["https://example.test/Guide"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        assert_eq!(panel.clipboard_scope(), Some(All));
        for ch in "类型：链接　Guide".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.clipboard_scope(), Some(Links));
        assert!(!panel.set_clipboard_filter(&history, |_| Links));
        assert_eq!(panel.clipboard_query(), Some("类型：链接　Guide"));
        assert!(panel.set_clipboard_filter(&history, |_| Images));
        assert_eq!(panel.clipboard_scope(), Some(Images));
        assert_eq!(panel.selected_clipboard(), None);
        assert!(panel.request_clipboard_clear(&history, ClipboardClearScope::All));
        assert_eq!(panel.clipboard_scope(), None);
        assert!(!panel.set_clipboard_filter(&history, |_| Text));
        assert!(panel.cancel_clipboard_clear());
        assert_eq!(panel.clipboard_query(), Some("type:image Guide"));
        assert!(panel.set_clipboard_filter(&history, |_| All));
        assert_eq!(panel.clipboard_query(), Some("Guide"));
        assert_eq!(panel.selected_clipboard(), Some(0));
        for ch in " type:text".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.clipboard_scope(), None);
        panel.clear_clipboard_query(&history);
        assert_eq!(panel.clipboard_scope(), Some(All));
    }

    #[test]
    fn clipboard_filter_cycle_never_truncates_a_query_or_changes_a_custom_filter() {
        let history = clipboard_history(&["Guide", "https://example.test/Guide"]);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for query in [
            "界".repeat(MAX_SHELL_QUERY_CHARS),
            "literal:type:link".into(),
            "type:link is:pinned Guide".into(),
        ] {
            panel.clear_clipboard_query(&history);
            for ch in query.chars() {
                panel.push_clipboard_query(ch, &history);
            }
            let selected = panel.selected_clipboard();
            assert!(!panel.set_clipboard_filter(&history, |_| ClipboardScope::Links));
            assert_eq!(panel.clipboard_query(), Some(query.as_str()));
            for backwards in [true, false] {
                assert!(!panel.set_clipboard_filter(&history, |scope| scope.adjacent(backwards)));
                assert_eq!(panel.clipboard_query(), Some(query.as_str()));
                assert_eq!(panel.selected_clipboard(), selected);
            }
        }
        let mut wifi = SystemUiState::wifi_picker("");
        assert!(!wifi.set_clipboard_filter(&history, |_| ClipboardScope::Pinned));
    }

    #[test]
    fn the_clipboard_picker_draws_a_query_bar_and_reopens_with_it_empty() {
        let history = clipboard_history(&["alpha"]);
        let mut panel = SystemUiState::clipboard_picker(&history);

        // Launcher-style: the bar is there from the start, caret included, so
        // the affordance is visible before the first keystroke. The footer
        // teaches how to cycle categories without knowing the field syntax.
        assert_eq!(panel.overlay_parts().query.as_deref(), Some(""));
        assert!(panel.overlay_parts().hint.contains("Ctrl+Tab filter"));
        assert!(panel.overlay_parts().hint.contains("Ctrl+P"));
        assert!(
            panel
                .overlay_parts()
                .hint
                .contains("Ctrl+Shift+Del keep pins")
        );
        assert!(panel.overlay_parts().hint.contains("Ctrl+Del clear all"));
        // A Wi-Fi picker without a passphrase prompt has no query bar.
        assert_eq!(SystemUiState::wifi_picker("").overlay_parts().query, None);

        panel.push_clipboard_query('a', &history);
        assert_eq!(panel.overlay_parts().query.as_deref(), Some("a"));

        // Closing and reopening rebuilds the panel from scratch, so the next
        // open starts unfiltered — the launcher's reopen behavior.
        let reopened = SystemUiState::clipboard_picker(&history);
        assert_eq!(reopened.clipboard_query(), Some(""));
        assert_eq!(reopened.overlay_parts().query.as_deref(), Some(""));
    }

    #[test]
    fn wallpaper_image_controls_keep_the_whole_library_while_searching() {
        use crate::jwm::features::{wallpaper::WallpaperTarget, wallpaper_controls};
        let config = crate::config::Config::default();
        let paths = [PathBuf::from("/walls/a.png"), PathBuf::from("/walls/b.png")];
        let mut picker = SystemUiState::wallpaper_picker(&paths, "/walls/b.png", "/walls");
        picker.set_wallpaper_astronomy_controls(
            config.behavior(),
            &["DP-1".into()],
            &WallpaperTarget::All,
        );
        assert_eq!(picker.selected_wallpaper(), Some("/walls/b.png"));
        for ch in "rotate this".chars() {
            picker.push_char(ch);
        }
        assert_eq!(
            picker.selected_wallpaper_choice(),
            Some(wallpaper_controls::ROTATE_GALLERY)
        );
        assert!(picker.selected_wallpaper().is_none());
        assert_eq!(
            picker.wallpaper_image_paths(),
            ["/walls/a.png", "/walls/b.png"]
        );
        let mut changed = config.clone();
        changed
            .set_values(
                &wallpaper_controls::changes(
                    config.behavior(),
                    wallpaper_controls::ROTATE_GALLERY,
                    &picker.wallpaper_image_paths(),
                )
                .unwrap(),
            )
            .unwrap();
        picker.set_wallpaper_astronomy_controls(
            changed.behavior(),
            &["DP-1".into()],
            &WallpaperTarget::All,
        );
        picker.refresh_wallpaper_picker(&paths, "/walls/a.png", "/walls", "updated".into());
        assert_eq!(
            picker.selected_wallpaper_choice(),
            Some(wallpaper_controls::ROTATE_GALLERY)
        );
        assert_eq!(picker.overlay_parts().query.as_deref(), Some("rotate this"));
        assert_eq!(picker.wallpaper_image_paths().len(), 2);
        picker.clear_search_query();
        let SystemUiState::ListPanel { rows, .. } = picker else {
            panic!("picker")
        };
        assert_eq!(
            rows.iter()
                .filter(|row| row.key == wallpaper_controls::ROTATE_GALLERY)
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.key == "jwm-wallpaper:image:stop-rotation")
                .count(),
            1
        );
    }

    #[test]
    fn wallpaper_scene_marker_tracks_connected_screens_and_keeps_layout_controls_together() {
        use crate::jwm::features::wallpaper::WallpaperTarget;
        let mut config = crate::config::Config::default();
        config
            .set_values(&[
                (
                    "behavior.wallpaper_effect".into(),
                    serde_json::json!("astronomy"),
                ),
                (
                    "behavior.wallpaper_astronomy_layout".into(),
                    serde_json::json!("independent"),
                ),
                (
                    "behavior.wallpaper_astronomy_outputs".into(),
                    serde_json::json!({
                        "DP-1": {"scene": "moon"}, "HDMI-1": {"scene": "moon"},
                        "DP-offline": {"scene": "mars"}
                    }),
                ),
            ])
            .unwrap();
        let mut picker =
            SystemUiState::wallpaper_picker(&[PathBuf::from("/walls/a.png")], "", "/walls");
        picker.set_wallpaper_astronomy_controls(
            config.behavior(),
            &["DP-1".into(), "HDMI-1".into()],
            &WallpaperTarget::All,
        );
        let SystemUiState::ListPanel { rows, .. } = picker else {
            panic!("picker")
        };
        let row = |key| rows.iter().find(|row| row.key == key).unwrap();
        assert!(row("jwm-effect:moon").text.contains('\u{f00c}'));
        assert!(!row("jwm-effect:astronomy").text.contains('\u{f00c}'));
        assert!(row("jwm-wallpaper:detail:scene").text.contains("Moon"));
        let image = rows
            .iter()
            .position(|row| row.key == "/walls/a.png")
            .unwrap();
        for layout in ["span", "mirror", "independent"] {
            assert!(
                rows.iter()
                    .position(|row| row.key == format!("jwm-wallpaper:layout:{layout}"))
                    .unwrap()
                    < image
            );
        }
    }

    #[test]
    fn celestial_picker_exposes_every_scene_layout_and_display_target() {
        use crate::jwm::features::wallpaper::{SCENE_CHOICES, WallpaperTarget};
        let config = crate::config::Config::default();
        let connectors = vec!["DP-1".into(), "HDMI-1".into()];
        let mut picker = SystemUiState::wallpaper_picker(&[], "", "/walls");
        let target = WallpaperTarget::Output("HDMI-1".into());
        picker.set_wallpaper_astronomy_controls(config.behavior(), &connectors, &target);
        assert_eq!(picker.wallpaper_target(), target);
        let SystemUiState::ListPanel { rows, .. } = &picker else {
            panic!("wallpaper list");
        };
        for (key, _, _) in SCENE_CHOICES {
            assert_eq!(rows.iter().filter(|row| row.key == key).count(), 1);
        }
        for key in [
            "jwm-wallpaper:layout:span",
            "jwm-wallpaper:layout:mirror",
            "jwm-wallpaper:layout:independent",
            "jwm-wallpaper:share:DP-1",
            "jwm-wallpaper:time:now",
        ] {
            assert!(rows.iter().any(|row| row.key == key), "missing {key}");
        }
        assert!(
            !rows
                .iter()
                .any(|row| row.key == "jwm-wallpaper:share:HDMI-1")
        );
    }

    #[test]
    fn celestial_picker_target_survives_filtering_and_a_late_image_scan() {
        use crate::jwm::features::wallpaper::WallpaperTarget;
        let config = crate::config::Config::default();
        let connectors = vec!["DP-1".into(), "HDMI-1".into()];
        let target = WallpaperTarget::Output("HDMI-1".into());
        let mut picker = SystemUiState::wallpaper_picker(&[], "", "/walls");
        picker.set_wallpaper_astronomy_controls(config.behavior(), &connectors, &target);
        for ch in "saturn".chars() {
            picker.push_char(ch);
        }
        assert_eq!(
            picker.selected_wallpaper_choice(),
            Some("jwm-effect:saturn")
        );
        picker.refresh_wallpaper_picker(
            &[PathBuf::from("/walls/Saturn.png")],
            "/walls/Saturn.png",
            "/walls",
            "finished".into(),
        );
        assert_eq!(picker.wallpaper_target(), target);
        assert_eq!(
            picker.selected_wallpaper_choice(),
            Some("jwm-effect:saturn")
        );
        assert_eq!(picker.selected_wallpaper(), None);
        assert_eq!(picker.overlay_parts().query.as_deref(), Some("saturn"));
        picker.clear_search_query();
        picker.set_wallpaper_astronomy_controls(config.behavior(), &["DP-1".into()], &target);
        assert_eq!(
            picker.wallpaper_target(),
            target,
            "unplug must never silently retarget a choice"
        );
        let SystemUiState::ListPanel { rows, .. } = &picker else {
            panic!("wallpaper list");
        };
        assert!(rows[0].text.contains("disconnected"));
    }

    #[test]
    fn the_side_preview_payload_is_the_highlighted_candidates_path() {
        let paths: Vec<std::path::PathBuf> =
            ["/walls/alps.jpg", "/walls/beach.png", "/walls/city.webp"]
                .iter()
                .map(std::path::PathBuf::from)
                .collect();
        // The current wallpaper is preselected, so its preview is what a
        // freshly opened picker asks for.
        let mut panel = SystemUiState::wallpaper_picker(&paths, "/walls/beach.png", "/walls");
        assert_eq!(panel.selected_wallpaper(), Some("/walls/beach.png"));

        // The path tracks the highlight on every move, byte-identical to the
        // key Enter would apply.
        panel.move_selection(1);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/city.webp"));
        panel.move_selection(-1);
        panel.move_selection(-1);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/alps.jpg"));
    }

    #[test]
    fn wallpaper_search_keeps_current_selection_and_filters_unicode_words() {
        let paths: Vec<PathBuf> = [
            "/walls/Été Alps.png",
            "/walls/Été Beach.png",
            "/walls/Winter Alps.png",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let mut panel = SystemUiState::wallpaper_picker(&paths, "/walls/Été Beach.png", "/walls");
        for ch in "ÉTÉ".chars() {
            panel.push_char(ch);
        }
        assert_eq!(panel.selected_wallpaper(), Some("/walls/Été Beach.png"));
        let parts = panel.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("ÉTÉ"));
        assert!(parts.title.ends_with("2/2"));
        assert!(parts.items[1].contains('\u{f00c}'));
        for ch in " alps".chars() {
            panel.push_char(ch);
        }
        assert_eq!(panel.selected_wallpaper(), Some("/walls/Été Alps.png"));
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 1);
        assert!(panel.has_search_query());
        panel.clear_search_query();
        assert!(!panel.has_search_query());
        assert_eq!(
            panel.overlay_parts().scroll.unwrap().total,
            paths.len() + crate::jwm::features::wallpaper::SCENE_CHOICES.len()
        );
        assert_eq!(panel.selected_wallpaper(), Some("/walls/Été Alps.png"));
    }

    #[test]
    fn wallpaper_filter_preserves_mouse_page_and_preview_row_identity() {
        let paths: Vec<PathBuf> = (0..50)
            .map(|index| {
                let group = if index % 2 == 0 { "alps" } else { "beach" };
                PathBuf::from(format!("/walls/{index:02}-{group}.png"))
            })
            .collect();
        let mut panel = SystemUiState::wallpaper_picker(&paths, "", "/walls");
        for ch in "alps".chars() {
            panel.push_char(ch);
        }
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 25);
        assert!(panel.page_selection(1));
        assert_eq!(panel.selected_wallpaper(), Some("/walls/24-alps.png"));
        assert_eq!(panel.select_visible_row(0), Some(true));
        assert_eq!(panel.selected_wallpaper(), Some("/walls/02-alps.png"));
        panel.jump_selection(true);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/48-alps.png"));
        panel.page_selection(1);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/48-alps.png"));
        panel.move_selection(1);
        assert_eq!(panel.selected_wallpaper(), Some("/walls/00-alps.png"));
        assert!(panel.seek_scroll(0.5));
        assert_eq!(panel.selected_wallpaper(), Some("/walls/24-alps.png"));
    }

    #[test]
    fn wallpaper_search_has_honest_no_match_and_effect_states() {
        use crate::jwm::features::wallpaper::SOLAR_SYSTEM_CHOICE;
        let mut panel = SystemUiState::wallpaper_picker(&[], "", "/walls");
        for ch in "solar system".chars() {
            panel.push_char(ch);
        }
        assert_eq!(panel.selected_wallpaper_choice(), Some(SOLAR_SYSTEM_CHOICE));
        assert!(panel.selected_wallpaper().is_none());
        panel.push_char('x');
        assert!(panel.selected_wallpaper_choice().is_none());
        let parts = panel.overlay_parts();
        assert!(parts.items[0].contains("No matching wallpapers"));
        assert_eq!(parts.selected, None);
        assert_eq!(parts.scroll, None);
        assert_eq!(panel.select_visible_row(0), None);
        panel.move_selection(1);
        panel.jump_selection(true);
        panel.page_selection(-1);
        assert!(!panel.seek_scroll(0.5));
        assert!(panel.selected_wallpaper_choice().is_none());
        panel.backspace();
        assert_eq!(panel.selected_wallpaper_choice(), Some(SOLAR_SYSTEM_CHOICE));
        panel.clear_search_query();
        panel.backspace();
        assert_eq!(panel.selected_wallpaper_choice(), Some(SOLAR_SYSTEM_CHOICE));
    }

    #[test]
    fn wallpaper_scan_adoption_keeps_typed_query_and_matching_highlight() {
        use crate::jwm::features::wallpaper::SOLAR_SYSTEM_CHOICE;
        let mut panel = SystemUiState::wallpaper_picker(&[], "", "/walls");
        for ch in "solar".chars() {
            panel.push_char(ch);
        }
        let paths = [PathBuf::from("/walls/solar.png")];
        panel.refresh_wallpaper_picker(&paths, "/walls/solar.png", "/walls", "partial scan".into());
        assert_eq!(panel.overlay_parts().query.as_deref(), Some("solar"));
        assert_eq!(panel.selected_wallpaper_choice(), Some(SOLAR_SYSTEM_CHOICE));
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 2);
        assert!(
            panel
                .overlay_parts()
                .items
                .iter()
                .any(|line| line.contains("partial scan"))
        );

        let mut untouched = SystemUiState::wallpaper_picker(&[], "", "/walls");
        untouched.refresh_wallpaper_picker(&paths, "/walls/solar.png", "/walls", String::new());
        assert_eq!(untouched.selected_wallpaper(), Some("/walls/solar.png"));
    }

    #[test]
    fn wallpaper_query_is_bounded_and_snapshot_searches_stay_independent() {
        let paths = [PathBuf::from("/walls/été.png")];
        let mut panel = SystemUiState::wallpaper_picker(&paths, "", "/walls");
        panel.push_char('\n');
        assert_eq!(panel.overlay_parts().query.as_deref(), Some(""));
        let mut snapshot = panel.clone();
        for _ in 0..MAX_SHELL_QUERY_CHARS + 10 {
            panel.push_char('é');
        }
        assert_eq!(
            panel.overlay_parts().query.unwrap().chars().count(),
            MAX_SHELL_QUERY_CHARS
        );
        assert!(panel.selected_wallpaper_choice().is_none());
        snapshot.push_char('é');
        assert_eq!(snapshot.selected_wallpaper(), Some("/walls/été.png"));
        assert_eq!(snapshot.overlay_parts().query.as_deref(), Some("é"));
        panel.clear_search_query();
        assert_eq!(panel.selected_wallpaper(), Some("/walls/été.png"));
    }

    #[test]
    fn the_side_preview_payload_is_absent_without_a_highlighted_candidate() {
        // An empty scan offers Astronomy, which has no image preview.
        let empty = SystemUiState::wallpaper_picker(&[], "", "/walls");
        assert!(empty.is_wallpaper_picker());
        assert!(empty.selected_wallpaper().is_none());

        // Other panels never carry one, and neither does a closed panel.
        let wifi = SystemUiState::wifi_picker("");
        assert!(wifi.selected_wallpaper().is_none());
        assert!(SystemUiState::Inactive.selected_wallpaper().is_none());
    }

    #[test]
    fn the_theme_picker_lists_known_themes_and_preselects_current() {
        let mut panel = SystemUiState::theme_picker("nord");
        assert!(panel.is_theme_picker());
        assert!(!panel.is_wallpaper_picker());
        assert_eq!(panel.selected_theme(), Some("nord"));
        assert_eq!(panel.overlay_parts().title, "THEME");
        assert!(panel.selected_wallpaper().is_none());

        {
            let SystemUiState::ListPanel { rows, selected, .. } = &panel else {
                panic!("theme picker is a list panel");
            };
            assert_eq!(rows.len(), crate::config::KNOWN_UI_THEMES.len());
            assert_eq!(rows[*selected].key, "nord");
            assert_eq!(rows[*selected].text, "nord [current]");
            assert!(rows.iter().any(|row| row.key == "tokyo-night"));
        }

        panel.move_selection(1);
        assert_eq!(panel.selected_theme(), Some("tokyo-night"));
    }

    #[test]
    fn theme_scope_and_preview_badges_do_not_move_the_selected_action() {
        let mut config = crate::config::Config::default();
        config
            .set_values(&[("appearance.ui_theme".into(), serde_json::json!("nord"))])
            .unwrap();
        let mut panel = SystemUiState::appearance_picker(&config);
        assert!(panel.overlay_parts().hint.contains("Ctrl+Enter"));
        panel.move_selection(1);
        config
            .set_values(&[("appearance.ui_theme".into(), serde_json::json!("paper"))])
            .unwrap();
        panel.refresh_appearance(&config, "Preview · configuration file unchanged");
        assert_eq!(panel.selected_theme(), Some("tokyo-night"));
        let SystemUiState::ListPanel { rows, message, .. } = &panel else {
            panic!("theme picker is a list panel");
        };
        assert_eq!(message, "Preview · configuration file unchanged");
        let marked: Vec<_> = rows
            .iter()
            .filter(|row| !row.key.starts_with('@') && row.text.ends_with(" [current]"))
            .map(|row| row.key.as_str())
            .collect();
        assert_eq!(marked, ["paper"]);
    }

    /// Neither monitor-lock row is a permanent fixture: one appears only
    /// while there is a monitor that could go behind a shade, the other only
    /// while one is behind one. A session with a single output sees neither.
    #[test]
    fn the_monitor_lock_rows_appear_only_when_they_have_something_to_do() {
        let kinds = |state: &SystemUiState| -> Vec<ControlKind> {
            let SystemUiState::ControlCenter { entries, .. } = state else {
                panic!("not a control center");
            };
            entries.iter().map(|entry| entry.kind).collect()
        };

        let single = SystemUiState::control_center(&ControlCenterInputs::default());
        assert!(!kinds(&single).contains(&ControlKind::LockMonitor));
        assert!(!kinds(&single).contains(&ControlKind::UnlockMonitor));
        // The session lock is always there, whatever the outputs do.
        assert!(kinds(&single).contains(&ControlKind::LockScreen));

        let can_lock = SystemUiState::control_center(&ControlCenterInputs {
            can_lock_monitor: true,
            ..Default::default()
        });
        assert!(kinds(&can_lock).contains(&ControlKind::LockMonitor));
        assert!(!kinds(&can_lock).contains(&ControlKind::UnlockMonitor));
        assert!(
            can_lock.overlay_text().contains("Lock This Monitor"),
            "the row has to say what it locks: {}",
            can_lock.overlay_text()
        );

        // Every monitor but this one is locked: nothing left to lock, and a
        // shade to lift. The row names which monitor, because by then the
        // user is not on it.
        let locked = SystemUiState::control_center(&ControlCenterInputs {
            locked_monitor: Some(1),
            ..Default::default()
        });
        assert!(!kinds(&locked).contains(&ControlKind::LockMonitor));
        assert!(kinds(&locked).contains(&ControlKind::UnlockMonitor));
        assert!(
            locked.overlay_text().contains("Unlock Monitor 1"),
            "the row has to name the monitor: {}",
            locked.overlay_text()
        );
    }

    #[test]
    fn switching_bluetooth_off_needs_a_second_enter() {
        let powered = crate::jwm::features::BluetoothState {
            present: true,
            powered: true,
        };
        let mut panel = SystemUiState::control_center(&ControlCenterInputs {
            bluetooth: Some(&powered),
            ..Default::default()
        });
        assert_eq!(panel.selected_control(), Some(ControlKind::Bluetooth));

        // First Enter arms and says so; nothing is switched.
        assert_eq!(panel.activate_control(), None);
        assert!(panel.control_is_armed());
        assert!(panel.overlay_parts().items[0].contains("Enter to confirm"));
        assert!(panel.overlay_parts().hint.contains("confirm"));

        // Second Enter goes through.
        assert_eq!(panel.activate_control(), Some(ControlKind::Bluetooth));
        assert!(!panel.control_is_armed());
    }

    #[test]
    fn switching_bluetooth_on_is_immediate() {
        let off = crate::jwm::features::BluetoothState {
            present: true,
            powered: false,
        };
        let mut panel = SystemUiState::control_center(&ControlCenterInputs {
            bluetooth: Some(&off),
            ..Default::default()
        });
        // Nothing to strand: turning the radio on cannot cost the user keys.
        assert_eq!(panel.activate_control(), Some(ControlKind::Bluetooth));
    }

    #[test]
    fn moving_off_an_armed_control_cancels_it() {
        let powered = crate::jwm::features::BluetoothState {
            present: true,
            powered: true,
        };
        let mut panel = SystemUiState::control_center(&ControlCenterInputs {
            bluetooth: Some(&powered),
            ..Default::default()
        });
        assert_eq!(panel.activate_control(), None);
        panel.move_selection(1);
        panel.move_selection(-1);

        assert!(!panel.control_is_armed());
        assert_eq!(
            panel.activate_control(),
            None,
            "it must arm again, not fire"
        );
    }

    #[test]
    fn ordinary_toggles_never_ask_for_confirmation() {
        for (kind, enabled) in [
            (ControlKind::NightLight, true),
            (ControlKind::DoNotDisturb, true),
            (ControlKind::Caffeine, true),
            (ControlKind::LockScreen, false),
            (ControlKind::Session, false),
            (ControlKind::Volume, true),
            (ControlKind::Network, true),
        ] {
            assert!(
                !needs_confirmation(kind, enabled),
                "{kind:?} must not need confirming"
            );
        }
    }

    #[test]
    fn connectivity_rows_appear_only_with_the_hardware() {
        let network = crate::jwm::features::NetworkState {
            wifi_enabled: true,
            connection: Some("ENGINEAI".to_string()),
            kind: crate::jwm::features::LinkKind::Wireless,
            signal: Some(72),
        };
        let bluetooth = crate::jwm::features::BluetoothState {
            present: true,
            powered: true,
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            network: Some(&network),
            bluetooth: Some(&bluetooth),
            ..Default::default()
        });
        let parts = state.overlay_parts();

        assert_eq!(state.selected_control(), Some(ControlKind::Network));
        assert!(parts.items[0].contains("ENGINEAI"));
        assert!(parts.items[0].contains("72%"));
        assert!(parts.items[1].contains("Bluetooth"));

        // A controller-less machine hides the Bluetooth row entirely.
        let no_controller = SystemUiState::control_center(&ControlCenterInputs {
            network: Some(&network),
            bluetooth: Some(&crate::jwm::features::BluetoothState::default()),
            ..Default::default()
        });
        assert!(
            !no_controller
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("Bluetooth"))
        );
    }

    #[test]
    fn battery_and_profile_rows_appear_only_with_the_hardware() {
        let battery = crate::jwm::features::BatteryState {
            percent: 64,
            status: crate::jwm::features::ChargeStatus::Discharging,
            time_remaining_mins: Some(95),
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            battery: Some(&battery),
            power_profile: Some("balanced"),
            ..Default::default()
        });
        let parts = state.overlay_parts();

        assert_eq!(state.selected_control(), Some(ControlKind::Battery));
        assert!(parts.items[0].contains("64%"));
        assert!(parts.items[0].contains("1h 35m left"));
        assert!(parts.items[1].contains("balanced"));

        // A desktop with neither shows neither row.
        let bare = SystemUiState::control_center(&ControlCenterInputs::default());
        let items = bare.overlay_parts().items;
        assert!(!items.iter().any(|row| row.contains("Battery")));
        assert!(!items.iter().any(|row| row.contains("Power Profile")));
    }

    #[test]
    fn notifications_use_font_independent_title_and_relevant_keys() {
        let empty = SystemUiState::notification_center(
            &crate::jwm::features::NotificationCenter::default(),
            3_000,
        )
        .overlay_parts();
        assert_eq!(empty.title, "!  NOTIFICATIONS");
        assert_eq!(empty.hint, "Esc  close");
        assert!(
            empty
                .items
                .iter()
                .any(|row| row.contains("No notifications"))
        );

        let mut center = center_with_actions();
        let populated = SystemUiState::notification_center(&center, 3_000).overlay_parts();
        assert!(populated.items[0].starts_with(".  "));
        assert!(
            !populated.items[0]
                .chars()
                .any(|ch| ('\u{e000}'..='\u{f8ff}').contains(&ch))
        );
        assert!(populated.hint.is_ascii());
        assert!(populated.hint.starts_with("Esc close"));
        for key in ["Click/Enter", "Left/Right", "1-6", "d dismiss", "c clear"] {
            assert!(populated.hint.contains(key), "missing {key}");
        }

        use crate::jwm::features::notifications::NotificationRequest;
        center.push(
            &NotificationRequest {
                summary: "No action needed".into(),
                urgency: 1,
                ..Default::default()
            },
            3_000,
            false,
        );
        let simple = SystemUiState::notification_center(&center, 3_000).overlay_parts();
        assert_eq!(
            simple.hint,
            "Esc close   / search   d/Enter dismiss   c clear"
        );
    }

    fn center_with_actions() -> crate::jwm::features::NotificationCenter {
        use crate::jwm::features::notifications::{NotificationAction, NotificationRequest};

        let act = |key: &str, label: &str| NotificationAction {
            key: key.into(),
            label: label.into(),
        };
        let mut center = crate::jwm::features::NotificationCenter::new();
        center.push(
            &NotificationRequest {
                app: "backup".into(),
                summary: "older".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        center.push(
            &NotificationRequest {
                app: "updater".into(),
                summary: "Update ready".into(),
                actions: vec![
                    act("later", "Later"),
                    act("default", "Restart now"),
                    act("notes", "Release notes"),
                ],
                ..Default::default()
            },
            2_000,
            false,
        );
        center
    }

    #[test]
    fn notification_search_hint_explains_what_enter_will_do() {
        let center = center_with_actions();
        let mut panel = SystemUiState::notification_center(&center, 2_000);
        panel.edit_notification_query(&center, NotificationEdit::Search(""));
        let hint = panel.overlay_parts().hint;
        assert!(hint.contains("←/→ action"));
        assert!(hint.contains("Enter activate"));
        assert!(!hint.contains("1-6"));
        panel.move_selection(1);
        assert_eq!(
            panel.overlay_parts().hint,
            "Esc end search   Enter/Del dismiss   Ctrl+U clear filter"
        );
        panel.edit_notification_query(&center, NotificationEdit::Type('z'));
        assert_eq!(
            panel.overlay_parts().hint,
            "Esc end search   Ctrl+U clear filter"
        );
    }

    #[test]
    fn notification_fields_distinguish_metadata_and_literal_colons() {
        use crate::jwm::features::notifications::{
            NotificationCenter, NotificationRequest, parse_action_args,
        };

        let mut center = NotificationCenter::new();
        let build = center.push(
            &NotificationRequest {
                app: "Build System".into(),
                summary: "Test failed".into(),
                body: "构建 app:editor https://example.org".into(),
                actions: parse_action_args(&serde_json::json!({"actions": ["opaque", "Retry"]})),
                urgency: 2,
                ..Default::default()
            },
            1_000,
            false,
        );
        let editor = center.push(
            &NotificationRequest {
                app: "Editor".into(),
                summary: "构建".into(),
                body: "Build system test failed".into(),
                ..Default::default()
            },
            2_000,
            true,
        );
        let result = |query: &str| {
            SystemUiState::notification_rows(&center, 3_000, Some(query.into()))
                .selected_notification_cursor()
                .map(|(id, _)| id)
        };
        assert_eq!(result("构建 build TEST"), Some(editor));
        assert_eq!(result("aPP:Build title:TEST body:构建 system"), Some(build));
        assert_eq!(
            result("应用：Build 标题：failed 正文：构建 有：操作 状态：紧急"),
            Some(build)
        );
        assert_eq!(result("is:critical has:actions"), Some(build));
        assert_eq!(result("is:muted"), Some(editor));
        assert_eq!(result("状态：免打扰 发送者:editor"), Some(editor));
        assert_eq!(result("https://example.org text:app:editor"), Some(build));
        for query in [
            "app:",
            "body:",
            "title:",
            "is:unknown",
            "has:",
            "opaque",
            "app:build body:failed",
        ] {
            assert_eq!(result(query), None, "{query}");
        }
    }

    #[test]
    fn notification_search_quotes_phrases_and_excludes_fields_without_crossing_boundaries() {
        use crate::jwm::features::notifications::{NotificationCenter, NotificationRequest};

        let mut center = NotificationCenter::new();
        let mut post = |app: &str, title: &str, body: &str, urgency, suppressed| {
            center.push(
                &NotificationRequest {
                    app: app.into(),
                    summary: title.into(),
                    body: body.into(),
                    urgency,
                    ..Default::default()
                },
                1_000,
                suppressed,
            )
        };
        let ready = post("Build System", "Release ready", "项目 报告", 1, false);
        let draft = post("Build System", "Release draft ready", "项目 报告", 0, true);
        let other = post("Build", "System release", "App:mail -draft", 2, false);
        let result = |query: &str| {
            SystemUiState::notification_rows(&center, 2_000, Some(query.into()))
                .selected_notification_cursor()
                .map(|(id, _)| id)
        };
        for input in [
            r#"APP:"build system" title:"release ready""#,
            "应用：“build system” 正文：“项目 报告” －状态：免打扰",
            r#""build system" -draft -has:actions"#,
            "is:normal -is:critical",
            "状态：普通",
        ] {
            assert_eq!(result(input), Some(ready), "{input}");
        }
        assert_eq!(result("is:low"), Some(draft));
        assert_eq!(result("状态：低"), Some(draft));
        assert_eq!(result(r#""app:mail" "-draft""#), Some(other));
        assert_eq!(result("text:-draft -app:mail"), Some(other));
        assert_eq!(result(r#"-app:"build system""#), Some(other));
        for invalid in [
            r#""system release ready""#,
            "-",
            "－",
            "-title:",
            "title: foo",
            r#"-app:"build system"#,
            "正文：“项目",
            r#""test"rest"#,
            r#"-"" "#,
            "-is:unknown",
            "－有：未知",
            "-has:",
            "is:critical -is:critical",
        ] {
            assert_eq!(result(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn notification_fields_match_canonical_equivalents_including_exclusions() {
        use crate::jwm::features::notifications::{NotificationCenter, NotificationRequest};
        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                app: "Me\u{301}mo".into(),
                summary: "Dernier été".into(),
                body: "한글".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        let result = |query: &str| {
            SystemUiState::notification_rows(&center, 2_000, Some(query.into()))
                .selected_notification_cursor()
                .map(|(id, _)| id)
        };
        assert_eq!(result("app:mémo title:e\u{301}té body:한글"), Some(id));
        assert_eq!(result("app:mémo -title:e\u{301}té"), None);
    }

    #[test]
    fn notification_filter_never_arms_a_neighbor_after_live_replacement() {
        use crate::jwm::features::notifications::{
            NotificationCenter, NotificationRequest, parse_action_args,
        };

        let mut center = NotificationCenter::new();
        let mut item = NotificationRequest {
            summary: "Ready".into(),
            actions: parse_action_args(&serde_json::json!({"actions": ["restart", "Restart"]})),
            ..Default::default()
        };
        let other = center.push(&item, 1_000, false);
        let id = center.push(&item, 2_000, false);
        let mut panel =
            SystemUiState::notification_rows(&center, 2_000, Some("title:ready".into()));
        assert_eq!(panel.selected_notification_cursor(), Some((id, 0)));
        item.summary = "Done".into();
        item.replaces_id = id;
        center.push(&item, 3_000, false);
        panel.refresh_notification_center(&center, 3_000);
        let overlay = panel.overlay_parts();
        assert_eq!(overlay.selected, None);
        assert!(overlay.title.contains("0/1"));
        assert_eq!(panel.notification_action_at(0), None);
        assert_eq!(panel.selected_notification(), None);
        center.close(other);
        panel.refresh_notification_center(&center, 4_000);
        item.replaces_id = 0;
        item.summary = "Ready".into();
        let newest = center.push(&item, 5_000, false);
        panel.refresh_notification_center(&center, 5_000);
        assert_eq!(panel.selected_notification(), None);
        panel.move_selection(1);
        assert_eq!(panel.selected_notification_cursor(), Some((newest, 0)));
    }

    #[test]
    fn notification_search_reapplies_terms_and_keeps_actions_attached_to_their_row() {
        use crate::jwm::features::notifications::{NotificationRequest, parse_action_args};

        let mut center = center_with_actions();
        let mut item = NotificationRequest {
            app: "JWM Mail".into(),
            summary: "Progress".into(),
            body: "构建完成".into(),
            actions: parse_action_args(
                &serde_json::json!({"actions": ["a", "Open", "b", "Later"]}),
            ),
            ..Default::default()
        };
        let id = center.push(&item, 4_000, true);
        let mut panel = SystemUiState::notification_center(&center, 4_000);
        panel.move_notification_action(1);
        panel.edit_notification_query(&center, NotificationEdit::Search(""));
        for ch in "完成 MAIL progress".chars() {
            panel.edit_notification_query(&center, NotificationEdit::Type(ch));
        }
        let overlay = panel.overlay_parts();
        assert_eq!(overlay.query.as_deref(), Some("完成 MAIL progress"));
        assert!(overlay.title.contains("1/1"));
        assert_eq!(panel.visible_row_target(0), Some(0));
        assert_eq!(panel.visible_row_target(1), None);
        assert_eq!(panel.notification_strip_visible_row(), Some(1));
        assert_eq!(panel.selected_notification(), Some((id, Some("b".into()))));

        // Matching traffic may move the row. Reordered action keys must not
        // cause Return to dispatch the button now occupying the old slot.
        let other = center.push(&item, 5_000, false);
        item.replaces_id = id;
        item.actions.reverse();
        center.push(&item, 5_000, true);
        panel.refresh_notification_center(&center, 5_000);
        assert_eq!(panel.selected_notification_cursor(), Some((id, 0)));
        assert_eq!(panel.notification_strip_visible_row(), Some(2));
        assert_eq!(panel.selected_notification(), Some((id, Some("b".into()))));

        center.close(other);
        panel.remove_notification(other);
        item.body = "Pending".into();
        center.push(&item, 6_000, true);
        panel.refresh_notification_center(&center, 6_000);
        assert!(panel.overlay_parts().items[0].contains("No matching notifications"));
        assert_eq!(panel.notification_strip_visible_row(), None);
        assert_eq!(panel.selected_notification(), None);
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert_eq!(panel.search_query(), None);
        assert_eq!(panel.selected_notification_cursor(), Some((id, 0)));
    }

    #[test]
    fn the_action_strip_sits_under_the_row_without_moving_the_highlight() {
        let mut panel = SystemUiState::notification_center(&center_with_actions(), 3_000);
        let parts = panel.overlay_parts();

        // The pill stays on the notification, and the chips are the line
        // after it — the compositor indexes items by line.
        assert_eq!(parts.selected, Some(0));
        assert!(parts.items[0].contains("Update ready"));
        assert!(parts.items[1].contains("Restart now"), "{:?}", parts.items);
        assert!(!parts.items[0].contains("Restart now"));

        // The cursor starts on the reserved key wherever the sender put it,
        // which is what keeps today's Return behaviour.
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("default")
        );

        // Left and Right step within the row and wrap.
        panel.move_notification_action(1);
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );
        panel.move_notification_action(1);
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("later")
        );
        panel.move_notification_action(-1);
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );

        // A digit names a chip by position; one past the end names nothing.
        assert_eq!(
            panel.notification_action_at(0).map(|(_, key)| key),
            Some("later".to_string())
        );
        assert_eq!(panel.notification_action_at(3), None);
    }

    #[test]
    fn a_row_without_actions_draws_no_strip_and_keeps_its_own_cursor() {
        let mut panel = SystemUiState::notification_center(&center_with_actions(), 3_000);
        panel.move_notification_action(1); // away from `default`
        panel.move_selection(1); // onto the older, action-less row

        let parts = panel.overlay_parts();
        assert_eq!(parts.items.len(), 2, "no strip for a row with no actions");
        assert_eq!(panel.selected_notification().expect("row").1, None);
        // Moving the action cursor on a row that has none does nothing.
        panel.move_notification_action(1);
        assert_eq!(panel.selected_notification().expect("row").1, None);

        // Back up: the other row kept the cursor the user left it on.
        panel.move_selection(-1);
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );
    }

    #[test]
    fn a_rebuild_puts_the_user_back_on_the_action_they_were_reading() {
        let center = center_with_actions();
        let mut panel = SystemUiState::notification_center(&center, 3_000);
        panel.move_notification_action(1);
        let held = panel.selected_notification_cursor().expect("held");

        // A notification arriving mid-pick rebuilds the panel; without this
        // the cursor would land on some other row's action.
        let mut rebuilt = SystemUiState::notification_center(&center, 4_000);
        rebuilt.restore_notification_cursor(held.0, held.1);
        assert_eq!(
            rebuilt.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );

        // A row that is gone by then leaves the fresh selection alone.
        rebuilt.restore_notification_cursor(9999, 2);
        assert_eq!(
            rebuilt.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );
    }

    #[test]
    fn notification_replacement_follows_the_selected_key_then_the_new_default() {
        use crate::jwm::features::notifications::{NotificationRequest, parse_action_args};

        let mut center = center_with_actions();
        let mut panel = SystemUiState::notification_center(&center, 3_000);
        panel.move_notification_action(-1); // Later
        let (id, _) = panel.selected_notification_cursor().unwrap();
        center.push(&NotificationRequest::default(), 4_000, false);

        // Keep the user's choice even when another row arrives and the
        // sender moves Restart now into the slot previously used by Later.
        let mut replace = |buttons: &[&str], expected: Option<&str>| {
            center.push(
                &NotificationRequest {
                    replaces_id: id,
                    actions: parse_action_args(&serde_json::json!({"actions": buttons})),
                    ..Default::default()
                },
                5_000,
                false,
            );
            panel.refresh_notification_center(&center, 5_000);
            assert_eq!(
                panel.selected_notification(),
                Some((id, expected.map(str::to_owned)))
            );
        };
        replace(
            &["default", "Restart now", "later", "Remind tomorrow"],
            Some("later"),
        );
        replace(&["default", "Details", "delete", "Delete"], Some("default"));
        replace(&[], None);
        replace(&["delete", "Delete", "default", "Details"], Some("default"));
    }

    #[test]
    fn hovering_a_chip_points_the_action_cursor_at_it() {
        let mut panel = SystemUiState::notification_center(&center_with_actions(), 3_000);
        // The cursor starts on the reserved `default` key, chip 1.
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("default")
        );

        assert!(!panel.hover_notification_action(1), "already there");
        assert!(panel.hover_notification_action(0));
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("later")
        );
        assert!(panel.hover_notification_action(2));
        assert_eq!(
            panel.selected_notification().expect("row").1.as_deref(),
            Some("notes")
        );

        // A chip past the end names nothing, and a row with fewer than two
        // actions has nowhere to move — the guard Left/Right live under.
        assert!(!panel.hover_notification_action(3));
        panel.move_selection(1); // the older, action-less row
        assert!(!panel.hover_notification_action(0));
        // A panel that is not the notification center has no cursor at all.
        assert!(!SystemUiState::lock().hover_notification_action(0));
    }

    #[test]
    fn shell_hub_groups_routes_and_maps_selection_past_headers() {
        let network = crate::jwm::features::NetworkState {
            wifi_enabled: true,
            ..Default::default()
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            notification_count: 3,
            clipboard_count: Some(8),
            wallpaper: Some("/home/test/Pictures/aurora.png"),
            ui_theme: Some("tokyo-night"),
            volume: Some((45, false)),
            network: Some(&network),
            ..Default::default()
        });

        assert_eq!(
            state.selected_control(),
            Some(ControlKind::Shell(ShellHubRoute::Applications))
        );
        let parts = state.overlay_parts();
        assert_eq!(parts.title, "\u{f1de}  JWM SHELL");
        let selected = parts.selected.expect("hub selection");
        assert_eq!(state.visible_row_target(selected), Some(0));
        assert!(parts.items[selected].contains("Applications"));
        assert!(
            parts
                .items
                .iter()
                .any(|row| row.contains("\u{2500}\u{2500} SHELL"))
        );
        assert!(parts.items.iter().any(|row| row.contains("3 waiting")));
        assert!(parts.items.iter().any(|row| row.contains("Remote Control")));
        assert!(parts.items.iter().any(|row| row.contains("8 saved")));
        assert!(parts.items.iter().any(|row| row.contains("aurora.png")));
        assert!(parts.items.iter().any(|row| row.contains("tokyo-night")));
        assert!(parts.items.iter().any(|row| row.contains("[T]")));
    }

    #[test]
    fn shell_hub_viewport_keeps_late_sections_visible() {
        let resources = crate::jwm::features::ResourceState {
            cpu_present: true,
            memory: Some(crate::jwm::features::MemoryUsage {
                total_kib: 1024,
                used_kib: 512,
            }),
            net_present: true,
            ..Default::default()
        };
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            clipboard_count: Some(1),
            resources: Some(&resources),
            volume: Some((20, false)),
            brightness: Some(70),
            ..Default::default()
        });

        for _ in 0..32 {
            if state.selected_control() == Some(ControlKind::Session) {
                break;
            }
            state.move_selection(1);
        }
        assert_eq!(state.selected_control(), Some(ControlKind::Session));
        let parts = state.overlay_parts();
        assert!(parts.items.len() <= SHELL_HUB_VISIBLE_LINES);
        let selected = parts.selected.expect("selection");
        assert!(parts.items[selected].contains("Session"));
        assert!(
            parts
                .items
                .iter()
                .any(|row| row.contains("\u{2500}\u{2500} SESSION"))
        );
    }

    #[test]
    fn resource_rows_appear_only_for_the_parts_proc_answered() {
        use crate::jwm::features::resources::{MemoryUsage, Throughput};

        let all = crate::jwm::features::ResourceState {
            cpu_present: true,
            cpu_percent: Some(37),
            memory: Some(MemoryUsage {
                total_kib: 32 * 1024 * 1024,
                used_kib: 8 * 1024 * 1024,
            }),
            net_present: true,
            throughput: Some(Throughput {
                rx_bytes_per_sec: 1024 * 1024,
                tx_bytes_per_sec: 0,
            }),
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            resources: Some(&all),
            ..Default::default()
        });
        let items = state.overlay_parts().items;
        assert!(items[0].contains("CPU") && items[0].contains("37%"));
        assert!(items[1].contains("Memory") && items[1].contains("25%"));
        assert!(items[2].contains("Network I/O"));

        // A container with no interface worth counting keeps the other two.
        let contained = crate::jwm::features::ResourceState {
            net_present: false,
            throughput: None,
            ..all
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            resources: Some(&contained),
            ..Default::default()
        });
        let items = state.overlay_parts().items;
        assert!(items.iter().any(|row| row.contains("CPU")));
        assert!(!items.iter().any(|row| row.contains("Network I/O")));

        // Nothing sampled yet: no rows at all, which is what keeps every
        // other panel test's row indices where they were.
        let bare = SystemUiState::control_center(&ControlCenterInputs::default());
        let items = bare.overlay_parts().items;
        assert!(!items.iter().any(|row| row.contains("CPU")));
        assert!(!items.iter().any(|row| row.contains("Memory")));
    }

    #[test]
    fn a_label_update_reaches_the_row_and_ignores_a_row_that_is_not_there() {
        use crate::jwm::features::resources::{self, Throughput};

        let present = crate::jwm::features::ResourceState {
            net_present: true,
            ..Default::default()
        };
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            resources: Some(&present),
            ..Default::default()
        });
        assert!(state.overlay_parts().items[0].contains(resources::UNKNOWN));

        state.update_control_label(
            ControlKind::NetworkThroughput,
            resources::throughput_row(Some(Throughput {
                rx_bytes_per_sec: 2 * 1024 * 1024,
                tx_bytes_per_sec: 1024,
            })),
        );
        let row = &state.overlay_parts().items[0];
        assert!(
            row.contains("2.0 MiB/s") && row.contains("1 KiB/s"),
            "{row}"
        );

        // The CPU row was never built on this machine; retyping it must not
        // panic or invent a row.
        state.update_control_label(ControlKind::Cpu, resources::cpu_row(Some(99)));
        assert!(
            !state
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("99%"))
        );
    }

    #[test]
    fn the_night_light_row_reflects_the_live_state() {
        let state = SystemUiState::control_center(&ControlCenterInputs {
            night_light: true,
            ..Default::default()
        });
        assert!(state.overlay_parts().items[0].contains("[ on ]"));
    }

    #[test]
    fn a_running_player_adds_the_media_row_on_top() {
        let media = crate::jwm::features::MediaState {
            player: "spotify".into(),
            identity: "Spotify".into(),
            status: crate::jwm::features::PlaybackStatus::Playing,
            title: "Blue in Green".into(),
            artist: "Miles Davis".into(),
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
            position_us: Some(161_000_000),
            length_us: Some(245_000_000),
            players: Vec::new(),
            player_details: Vec::new(),
            art_path: None,
        };
        let state = SystemUiState::control_center(&ControlCenterInputs {
            media: Some(&media),
            volume: Some((45, false)),
            ..Default::default()
        });

        assert_eq!(state.selected_control(), Some(ControlKind::Media));
        let parts = state.overlay_parts();
        assert!(parts.items[0].contains("Blue in Green"));
        assert!(
            parts.items[0].contains("2:41 / 4:05"),
            "the row carries the polled position: {}",
            parts.items[0]
        );
        assert!(parts.items[1].contains("45%"));
    }

    #[test]
    fn restoring_the_selection_clamps_when_rows_disappear() {
        // Selection sat past the end of a shorter, rebuilt panel; it must land
        // on the last row instead of pointing nowhere.
        let mut rebuilt = SystemUiState::control_center(&ControlCenterInputs::default());
        rebuilt.restore_control_selection(9);
        assert_eq!(rebuilt.selected_control(), Some(ControlKind::Session));
    }

    #[test]
    fn async_control_rows_do_not_move_the_selected_action() {
        let mut original = SystemUiState::control_center(&ControlCenterInputs::default());
        original.restore_control_selection(1);
        assert_eq!(original.selected_control(), Some(ControlKind::DoNotDisturb));

        let mut rebuilt = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((55, false)),
            brightness: Some(70),
            audio_output: Some("Speakers"),
            power_profile: Some("balanced"),
            ..Default::default()
        });
        rebuilt.restore_control_selection_kind(original.selected_control(), 1);
        assert_eq!(rebuilt.selected_control(), Some(ControlKind::DoNotDisturb));
    }

    #[test]
    fn a_disappeared_control_kind_falls_back_to_the_old_index() {
        let original = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((55, false)),
            ..Default::default()
        });
        assert_eq!(original.selected_control(), Some(ControlKind::Volume));

        let mut rebuilt = SystemUiState::control_center(&ControlCenterInputs::default());
        rebuilt.restore_control_selection_kind(original.selected_control(), 0);
        assert_eq!(rebuilt.selected_control(), Some(ControlKind::NightLight));
    }

    #[test]
    fn control_center_selection_wraps_and_updates_write_back() {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        state.move_selection(-1);
        assert_eq!(state.selected_control(), Some(ControlKind::Session));
        state.move_selection(1);
        assert_eq!(state.selected_control(), Some(ControlKind::Volume));

        state.update_control(ControlKind::Volume, 50, true);
        let parts = state.overlay_parts();
        assert!(parts.items[0].contains("mute"));
        // A muted slider renders an empty bar.
        assert!(!parts.items[0].contains('\u{2588}'));
    }

    #[test]
    fn wheel_over_a_slider_row_adjusts_it_instead_of_browsing() {
        let state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        // Flat list order: volume, brightness, then the toggles/actions.
        assert_eq!(state.control_at_visible_row(0), Some(ControlKind::Volume));
        assert_eq!(
            state.control_at_visible_row(1),
            Some(ControlKind::Brightness)
        );
        assert_eq!(
            state.control_at_visible_row(2),
            Some(ControlKind::NightLight)
        );

        // Wheel-up arrives as a negative direction and raises the value, the
        // same sign convention as the Left/Right keys.
        assert_eq!(
            state.wheel_slider_step(0, -1),
            Some((ControlKind::Volume, SLIDER_STEP))
        );
        assert_eq!(
            state.wheel_slider_step(1, 1),
            Some((ControlKind::Brightness, -SLIDER_STEP))
        );
        // Rows that are not sliders / Power Profile keep the browsing
        // behavior, and a row past the end is nobody's step target.
        assert_eq!(state.wheel_slider_step(2, -1), None);
        assert_eq!(state.wheel_slider_step(99, -1), None);
    }

    #[test]
    fn wheel_over_power_profile_cycles_like_a_slider() {
        let state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            brightness: Some(60),
            power_profile: Some("balanced"),
            ..Default::default()
        });
        // Flat: Volume, Brightness, Power Profile, Night Light, …
        assert_eq!(
            state.control_at_visible_row(2),
            Some(ControlKind::PowerProfile)
        );
        assert_eq!(
            state.wheel_slider_step(2, -1),
            Some((ControlKind::PowerProfile, SLIDER_STEP))
        );
        assert_eq!(
            state.wheel_slider_step(2, 1),
            Some((ControlKind::PowerProfile, -SLIDER_STEP))
        );
        assert_eq!(
            state.control_at_visible_row(3),
            Some(ControlKind::NightLight)
        );
        assert_eq!(state.wheel_slider_step(3, -1), None);
    }

    #[test]
    fn wheel_slider_step_tracks_rows_through_section_headings() {
        let state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            volume: Some((45, false)),
            ..Default::default()
        });
        // Section headings shift the volume row's visual index; the mapping
        // must follow entries, not positions. Heading rows map to no entry
        // and are never sliders.
        let volume_row =
            (0..32).find(|row| state.control_at_visible_row(*row) == Some(ControlKind::Volume));
        let volume_row = volume_row.expect("the hub lists a volume row");
        assert_eq!(
            state.wheel_slider_step(volume_row, -1),
            Some((ControlKind::Volume, SLIDER_STEP))
        );
    }

    #[test]
    fn wheel_slider_step_is_none_outside_the_control_center() {
        let state = SystemUiState::lock();
        assert_eq!(state.wheel_slider_step(0, -1), None);
    }

    #[test]
    fn slider_bar_is_twenty_cells() {
        for percent in [0u8, 45, 100] {
            assert_eq!(slider_bar(percent).chars().count(), 20);
        }
        assert_eq!(slider_bar(0).matches('\u{2588}').count(), 0);
        assert_eq!(slider_bar(100).matches('\u{2588}').count(), 20);
        assert_eq!(slider_bar(50).matches('\u{2588}').count(), 10);
    }

    #[test]
    fn slider_rows_are_built_from_the_parts_pointer_math_measures() {
        let (prefix, bar, suffix) = slider_row_parts(ControlKind::Volume, 45, false).unwrap();
        assert_eq!(prefix, "\u{f028}  Volume       ");
        assert_eq!(bar, slider_bar(45));
        assert_eq!(suffix, "    45%");
        let volume = ControlEntry::simple(ControlKind::Volume, 45, false);
        assert_eq!(
            SystemUiState::control_row_text(&volume),
            format!("{prefix}{bar}{suffix}")
        );

        // A muted row keeps the value it had but draws the muted icon, an
        // empty bar and the word — exactly what the pre-refactor arm built.
        let muted = ControlEntry::simple(ControlKind::Volume, 45, true);
        let row = SystemUiState::control_row_text(&muted);
        assert!(row.starts_with('\u{f026}'));
        assert!(row.ends_with("mute"));
        assert!(!row.contains('\u{2588}'));

        let (prefix, bar, suffix) = slider_row_parts(ControlKind::Brightness, 60, false).unwrap();
        assert_eq!(prefix, "\u{f185}  Brightness   ");
        assert_eq!(bar, slider_bar(60));
        assert_eq!(suffix, "    60%");
        let brightness = ControlEntry::simple(ControlKind::Brightness, 60, false);
        assert_eq!(
            SystemUiState::control_row_text(&brightness),
            format!("{prefix}{bar}{suffix}")
        );

        // Non-slider rows have no parts to measure.
        assert!(slider_row_parts(ControlKind::NightLight, 0, true).is_none());
    }

    /// An over-long font description skips fontconfig entirely
    /// (`compositor_font`'s own tests pin that), so measuring drops to the
    /// bitmap fallback of 12 px a glyph and no margin — deterministic on any
    /// machine. The 16-glyph slider prefix then puts the bar's start at
    /// 192 − TEXT_PAD = 190 px, spanning 240 − 2·TEXT_PAD = 236 px.
    fn fallback_font() -> String {
        "x".repeat(1100)
    }

    #[test]
    fn muted_glass_volume_rail_has_zero_fill_but_keeps_its_hit_span() {
        let font = fallback_font();
        let state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, true)),
            ..Default::default()
        });
        let rail = state
            .control_rail(
                ControlKind::Volume,
                state.overlay_parts().items.len(),
                &font,
                18.0,
                true,
            )
            .unwrap();
        assert!(rail.pressed);
        assert_eq!(rail.percent, 0);
        let [start, width] = rail.span;
        assert_eq!(
            state.slider_press_at_visible_row(rail.row, start + width * 0.5, &font, 18.0),
            Some((ControlKind::Volume, 50))
        );
    }

    #[test]
    fn audio_fallback_uses_the_same_icon_for_painting_and_input() {
        let font = fallback_font();
        let mut output = "\u{f028}  Output      Dummy output ?".to_owned();
        use_control_center_audio_fallback(&mut output, &font);
        assert_eq!(output, ">  Output      Dummy output ?");
        let mut mic = "\u{f131}  Input       Dummy input ?".to_owned();
        use_control_center_audio_fallback(&mut mic, &font);
        let resolved = control_center_mic_icon(Some(true), &font);
        assert_eq!(mic, format!("{resolved}  Input       Dummy input ?"));
        assert_eq!(resolved, "x");
        let measure = |text: &str| text.chars().count() as f32 * 12.0;
        assert_eq!(
            audio_input_click_action(2.0, measure, resolved),
            AudioInputClick::ToggleMute
        );
        assert_eq!(
            audio_input_click_action(10.0, measure, resolved),
            AudioInputClick::OpenPicker
        );

        let (mut prefix, bar, suffix) = slider_row_parts(ControlKind::Volume, 42, false).unwrap();
        let painted = format!("{prefix}{bar}{suffix}");
        use_control_center_audio_fallback(&mut prefix, &font);
        let mut painted = painted;
        use_control_center_audio_fallback(&mut painted, &font);
        assert_eq!(painted, format!("{prefix}{bar}{suffix}"));
    }

    #[test]
    fn shared_slider_spans_match_painted_boundaries_without_icon_fonts() {
        let font = fallback_font();
        for (kind, enabled) in [
            (ControlKind::Volume, false),
            (ControlKind::Volume, true),
            (ControlKind::Brightness, false),
        ] {
            let (start, span) = slider_track_span(kind, 45, enabled, &font, 18.0).unwrap();
            let at = |x| slider_value_from_x(kind, 45, enabled, x, &font, 18.0, false);
            assert_eq!(at(start - 0.5), None);
            assert_eq!(at(start), Some(0));
            assert_eq!(at(start + span / 2.0), Some(50));
            assert_eq!(at(start + span), Some(100));
            assert_eq!(at(start + span + 0.5), None);
        }
        assert!(slider_track_span(ControlKind::NightLight, 0, true, &font, 18.0).is_none());
    }

    #[test]
    fn slider_press_maps_the_bar_span_onto_percent() {
        let font = fallback_font();
        let at = |text_x| {
            slider_value_from_x(ControlKind::Volume, 45, false, text_x, &font, 18.0, false)
        };
        assert_eq!(at(190.0), Some(0));
        assert_eq!(at(190.0 + 11.8), Some(5), "one cell in twenty is 5%");
        assert_eq!(at(190.0 + 118.0), Some(50));
        assert_eq!(at(190.0 + 236.0), Some(100));
        // Off the bar the press is not the slider's: the label side and the
        // value side keep the row's ordinary click.
        assert_eq!(at(0.0), None);
        assert_eq!(at(189.9), None);
        assert_eq!(at(426.1), None);
        // The muted row draws the other icon and an all-empty bar; the
        // measured strings must be the ones actually drawn.
        let muted_at =
            |text_x| slider_value_from_x(ControlKind::Volume, 45, true, text_x, &font, 18.0, false);
        assert_eq!(muted_at(190.0 + 236.0), Some(100));
        assert_eq!(muted_at(189.9), None);
    }

    #[test]
    fn slider_drag_pegs_positions_off_the_bar_to_its_ends() {
        let font = fallback_font();
        let at = |text_x| {
            slider_value_from_x(
                ControlKind::Brightness,
                60,
                false,
                text_x,
                &font,
                18.0,
                true,
            )
        };
        assert_eq!(at(190.0 + 118.0), Some(50));
        assert_eq!(at(0.0), Some(0));
        assert_eq!(at(189.9), Some(0));
        assert_eq!(at(426.1), Some(100));
        assert_eq!(at(9000.0), Some(100));
    }

    #[test]
    fn slider_value_is_none_for_non_slider_rows() {
        let font = fallback_font();
        for clamp in [false, true] {
            assert_eq!(
                slider_value_from_x(ControlKind::NightLight, 0, true, 300.0, &font, 18.0, clamp),
                None
            );
            assert_eq!(
                slider_value_from_x(ControlKind::Media, 0, false, 300.0, &font, 18.0, clamp),
                None
            );
        }
    }

    /// The fallback font measures 12 px a glyph with no margin, so the
    /// strip's gutter (8 glyphs) ends at 96 − TEXT_PAD = 94 px and every
    /// chip's span follows from its own glyph count.
    #[test]
    fn the_chip_under_a_pointer_is_measured_not_guessed() {
        use crate::jwm::features::notifications::{NotificationAction, action_strip_parts};

        let act = |key: &str, label: &str| NotificationAction {
            key: key.into(),
            label: label.into(),
        };
        // " 1 Later" (8), "*2 Restart now" (14), " 3 Release notes"
        // (16), three glyphs of gap between neighbors.
        let parts = action_strip_parts(
            &[
                act("later", "Later"),
                act("default", "Restart now"),
                act("notes", "Release notes"),
            ],
            1,
        );
        let font = fallback_font();
        let at = |text_x| notification_chip_at_x(&parts, text_x, &font, 18.0);
        assert_eq!(at(0.0), None);
        assert_eq!(at(93.9), None, "the gutter names nothing");
        assert_eq!(at(94.0), Some(0));
        assert_eq!(at(190.0), Some(0));
        assert_eq!(at(190.1), None, "the gap between chips names nothing");
        assert_eq!(at(225.9), None);
        assert_eq!(at(226.0), Some(1));
        assert_eq!(at(394.0), Some(1));
        assert_eq!(at(394.1), None);
        assert_eq!(at(430.0), Some(2));
        assert_eq!(at(622.0), Some(2));
        assert_eq!(at(622.1), None, "past the last chip is nobody's");

        // The spans come from the strings actually drawn, cursor mark
        // included: with the cursor on chip 0 the measured chips start with
        // the selection mark. (The fallback font draws every glyph 12 px wide,
        // so the mark moves nothing here; with a real face it is wider than
        // the blank it replaces, and measuring the drawn pieces is what
        // keeps the spans right.)
        let marked = action_strip_parts(
            &[
                act("later", "Later"),
                act("default", "Restart now"),
                act("notes", "Release notes"),
            ],
            0,
        );
        assert!(marked.chips[0].starts_with('*'));
        assert_eq!(notification_chip_at_x(&marked, 94.0, &font, 18.0), Some(0));
        assert_eq!(notification_chip_at_x(&marked, 190.0, &font, 18.0), Some(0));

        // No chips, no hit.
        let empty = action_strip_parts(&[], 0);
        assert_eq!(notification_chip_at_x(&empty, 94.0, &font, 18.0), None);
    }

    #[test]
    fn a_press_on_the_strip_names_the_chip_and_its_notification() {
        let panel = SystemUiState::notification_center(&center_with_actions(), 3_000);
        let font = fallback_font();
        let id = panel.selected_notification().expect("row").0;
        // The strip is the line under the selected row; its spans are the
        // ones `the_chip_under_a_pointer_is_measured_not_guessed` measured.
        assert_eq!(panel.notification_strip_visible_row(), Some(1));
        let at = |visual_row, text_x| {
            panel.notification_strip_chip_at_visible_row(visual_row, text_x, &font, 18.0)
        };
        assert_eq!(at(1, 94.0), Some((id, "later".to_string(), 0)));
        assert_eq!(at(1, 226.0), Some((id, "default".to_string(), 1)));
        assert_eq!(at(1, 622.0), Some((id, "notes".to_string(), 2)));
        assert_eq!(at(1, 0.0), None, "the gutter");
        assert_eq!(at(1, 200.0), None, "the gap between the first two chips");
        // Rows that are not the strip — the notification's own row included
        // — keep their ordinary click.
        assert_eq!(at(0, 94.0), None);
        assert_eq!(at(2, 94.0), None);
        assert_eq!(at(99, 94.0), None);
        let lock = SystemUiState::lock();
        assert_eq!(
            lock.notification_strip_chip_at_visible_row(0, 94.0, &font, 18.0),
            None
        );
    }

    #[test]
    fn slider_press_at_visible_row_follows_entries_through_section_headings() {
        let state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            volume: Some((45, false)),
            brightness: Some(60),
            ..Default::default()
        });
        let font = fallback_font();
        let volume_row =
            (0..32).find(|row| state.control_at_visible_row(*row) == Some(ControlKind::Volume));
        let volume_row = volume_row.expect("the hub lists a volume row");
        assert_eq!(
            state.slider_press_at_visible_row(volume_row, 190.0 + 118.0, &font, 18.0),
            Some((ControlKind::Volume, 50))
        );
        // The row's label area is not the bar, and a section-heading row is
        // nobody's slider.
        assert_eq!(
            state.slider_press_at_visible_row(volume_row, 10.0, &font, 18.0),
            None
        );
        assert_eq!(
            state.slider_press_at_visible_row(0, 190.0 + 118.0, &font, 18.0),
            None
        );
        assert_eq!(
            state.slider_press_at_visible_row(99, 190.0 + 118.0, &font, 18.0),
            None
        );
        let lock = SystemUiState::lock();
        assert_eq!(
            lock.slider_press_at_visible_row(0, 300.0, &font, 18.0),
            None
        );
    }

    #[test]
    fn slider_drag_value_reads_the_entrys_current_state() {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, true)),
            ..Default::default()
        });
        let font = fallback_font();
        assert_eq!(
            state.slider_drag_value(ControlKind::Volume, 190.0 + 236.0, &font, 18.0),
            Some(100)
        );
        // No brightness row exists, so there is nothing to drag.
        assert_eq!(
            state.slider_drag_value(ControlKind::Brightness, 300.0, &font, 18.0),
            None
        );
        // After a mid-drag unmute the entry changed; the next motion's value
        // is computed from what the row now draws.
        state.update_control(ControlKind::Volume, 80, false);
        assert_eq!(
            state.slider_drag_value(ControlKind::Volume, 190.0 + 118.0, &font, 18.0),
            Some(50)
        );
    }

    #[test]
    fn control_center_ignores_text_input() {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            volume: Some((45, false)),
            ..Default::default()
        });
        state.push_char('x');
        state.backspace();
        assert_eq!(state.selected_control(), Some(ControlKind::Volume));
        assert!(state.is_active());
        state.cancel();
        assert!(!state.is_active());
    }

    #[test]
    fn desktop_exec_expands_literals_and_context_once() {
        assert_eq!(
            parse_exec("foo %% %%literal --ratio=100%% %f %F %u %U"),
            ["foo", "%", "%literal", "--ratio=100%"]
        );
        assert_eq!(
            expand_desktop_exec(
                "foo %c --title=%c %i %k",
                "Name %U with spaces",
                Some("icon %f"),
                Some(Path::new("/tmp/a desktop.desktop"))
            ),
            [
                "foo",
                "Name %U with spaces",
                "--title=Name %U with spaces",
                "--icon",
                "icon %f",
                "/tmp/a desktop.desktop"
            ]
        );
        assert_eq!(
            parse_exec("foo %i %k %d %D %n %N %v %m --safe"),
            ["foo", "--safe"]
        );
        for invalid in [
            "foo %z",
            "foo --icon=%i",
            "foo --files=%F",
            "foo --url=%U",
            "foo trailing%",
        ] {
            assert!(parse_exec(invalid).is_empty(), "{invalid}");
        }
    }

    #[test]
    fn desktop_scan_expands_exec_fields_with_entry_context() {
        let root = std::env::temp_dir().join(format!(
            "jwm-exec-fields-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("fields.desktop");
        fs::write(&path, "[Desktop Entry]\nName=Fields app\nIcon=fields-icon\nExec=fields %% --ratio=100%% %c %i %k %U\n").unwrap();
        let mut entries = Vec::new();
        scan_desktop_dir(
            &root,
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &[],
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].command,
            [
                "fields",
                "%",
                "--ratio=100%",
                "Fields app",
                "--icon",
                "fields-icon",
                path.to_str().unwrap()
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_finds_shipped_apps_by_desktop_search_aliases() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/jwm_apps/dist");
        let mut entries = Vec::new();
        scan_desktop_dir(
            &root,
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &[],
        );
        assert_eq!(entries.len(), 2);
        let entries: Arc<[LaunchEntry]> = entries.into();
        for (query, name, executable) in [
            ("备忘录", "JWM Notes", "jwm-notes"),
            ("JWM 备忘录", "JWM Notes", "jwm-notes"),
            ("图片查看器", "JWM Image Viewer", "jwm-image-viewer"),
            ("照片", "JWM Image Viewer", "jwm-image-viewer"),
            ("notes", "JWM Notes", "jwm-notes"),
            ("image viewer", "JWM Image Viewer", "jwm-image-viewer"),
            ("memo", "JWM Notes", "jwm-notes"),
            ("editor", "JWM Notes", "jwm-notes"),
        ] {
            let mut state = launcher_with(&[], "");
            state.set_launcher_entries(Arc::clone(&entries));
            for ch in query.chars() {
                state.push_char(ch);
            }
            let choice = state
                .selected_launch()
                .unwrap_or_else(|| panic!("missing {query:?}"));
            assert_eq!(choice.id, name, "query {query:?}");
            assert_eq!(choice.command, [executable, "--"], "query {query:?}");
            assert!(!choice.terminal);
        }
    }

    #[test]
    fn desktop_locales_ignore_codesets_and_prefer_country_to_modifier() {
        assert_eq!(
            desktop_locale_order("sr_RS.UTF-8@latin"),
            ["sr_RS@latin", "sr_RS", "sr@latin", "sr"]
        );
        assert_eq!(desktop_locale_order("ca@valencia"), ["ca@valencia", "ca"]);
        assert_eq!(desktop_locale_order("zh_CN.UTF-8"), ["zh_CN", "zh"]);
        for locale in ["C.UTF-8", "POSIX", "", "bad]", &"a".repeat(129)] {
            assert!(desktop_locale_order(locale).is_empty());
        }
    }

    #[test]
    fn desktop_labels_select_each_translation_even_after_the_alias_limit() {
        let locales = desktop_locale_order("zh_CN.UTF-8");
        let keywords = (0..MAX_DESKTOP_SEARCH_ALIASES)
            .map(|i| format!("other{i};"))
            .collect::<String>();
        let mut labels = DesktopLabels::default();
        labels.collect("Keywords[fr]", &keywords, &locales);
        labels.collect("Name[zh_CN]", r"中文\n名称", &locales);
        labels.collect("Name[zh]", "较低优先级", &locales);
        labels.collect("GenericName[zh]", "图像查看器", &locales);
        labels.collect("Keywords[zh]", "图形;", &locales);
        labels.collect("Keywords[zh_CN]", r"照片;相册\;图库;", &locales);
        let (label, aliases) = labels.resolve(r"Image\sViewer");
        assert_eq!(label, "中文 名称");
        assert_eq!(aliases.len(), MAX_DESKTOP_SEARCH_ALIASES);
        assert_eq!(
            &aliases[..4],
            ["image viewer", "图像查看器", "照片", "相册;图库"]
        );
    }

    #[test]
    fn blank_desktop_names_keep_localized_labels_and_use_stable_ids() {
        let root =
            std::env::temp_dir().join(format!("jwm-blank-name-{:016x}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        for (file, name) in [("cloud", ""), ("cloud-beta", r"\s")] {
            fs::write(
                root.join(format!("{file}.desktop")),
                format!("[Desktop Entry]\nName={name}\nName[zh_CN]=云朵\nExec=cloud %c\n"),
            )
            .unwrap();
        }
        for locale in ["C", "zh_CN.UTF-8"] {
            let mut entries = Vec::new();
            scan_desktop_dir(
                &root,
                &mut entries,
                &mut HashSet::new(),
                &mut ApplicationScanBudget::default(),
                &desktop_locale_order(locale),
            );
            assert_eq!(entries.len(), 2);
            for entry in entries {
                assert_eq!(entry.desktop_id.as_deref(), Some(entry.name.as_str()));
                assert_eq!(
                    entry.label(),
                    if locale == "C" { &entry.name } else { "云朵" }
                );
                assert_eq!(entry.command[1], entry.label());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_source_filters_do_not_depend_on_a_utf8_desktop_id() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let file = std::ffi::OsStr::from_bytes(b"edit-\xff.desktop");
        fs::write(
            root.path().join(file),
            "[Desktop Entry]\nName=Editor\nExec=edit\n",
        )
        .unwrap();
        let mut entries = Vec::new();
        scan_desktop_dir(
            root.path(),
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &[],
        );
        assert_eq!(entries.len(), 1);
        assert!(entries[0].desktop_id.is_none());
        let mut state = launcher_with(&[], "");
        state.set_launcher_entries(entries.into());
        for ch in "apps: is:desktop".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_launch().unwrap().id, "Editor");
        state.clear_search_query();
        for ch in "apps: is:path".chars() {
            state.push_char(ch);
        }
        assert!(state.selected_launch().is_none());
    }

    #[test]
    fn launcher_displays_and_expands_translations_without_changing_history_ids() {
        let root = std::env::temp_dir().join(format!(
            "jwm-desktop-translations-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("tool.desktop"),
            "[Desktop Entry]\nName=Original\nName[fr]=Éditeur\\s%k\nGenericName=Writer\nComment[fr]=Écrire ici\nComment=Write here\nExec=tool %c\n",
        )
        .unwrap();
        let mut entries = Vec::new();
        scan_desktop_dir(
            &root,
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &desktop_locale_order("fr_CA.UTF-8"),
        );
        fs::remove_dir_all(root).unwrap();
        assert_eq!(entries[0].sort_key, "éditeur %k");
        let entries: Arc<[LaunchEntry]> = entries.into();
        for query in [
            "éditeur",
            "e\u{301}diteur",
            "original",
            "writer",
            "apps: name:e\u{301}diteur alias:writer",
        ] {
            let mut state = launcher_with(&[], "");
            state.set_launcher_entries(Arc::clone(&entries));
            for ch in query.chars() {
                state.push_char(ch);
            }
            assert_eq!(state.overlay_parts().items[0], "Éditeur %k");
            assert_eq!(state.launcher_detail().unwrap().body, "Écrire ici");
            let choice = state.selected_launch().unwrap();
            assert_eq!(choice.id, "Original");
            assert_eq!(choice.command, ["tool", "Éditeur %k"]);
        }
    }

    #[test]
    fn desktop_search_aliases_are_independent_and_only_from_the_main_group() {
        let root = std::env::temp_dir().join(format!(
            "jwm-desktop-aliases-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("aliases.desktop"),
            r"[Desktop Entry]
Name=Primary
Name[fr_CA]=Éditeur\sPhoto
Name[]=invalid locale
Exec=unchanged %c
Keywords=;Landscape;Arc\;de\sTriomphe;back\\;Last;LANDSCAPE;;
Keywords[zh_CN]=相册;
[Desktop Action Other]
Name[zh_CN]=操作别名
Keywords=action-only;
",
        )
        .unwrap();
        let mut entries = Vec::new();
        scan_desktop_dir(
            &root,
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &[],
        );
        fs::remove_dir_all(root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Primary");
        assert_eq!(entries[0].command, ["unchanged", "Primary"]);
        assert_eq!(
            entries[0].aliases,
            [
                "éditeur photo",
                "landscape",
                "arc;de triomphe",
                "back\\",
                "last",
                "相册",
            ]
        );
        let mut many = Vec::new();
        for i in 0..100 {
            push_desktop_alias(&mut many, i.to_string());
        }
        assert_eq!(many.len(), MAX_DESKTOP_SEARCH_ALIASES);
    }

    #[test]
    fn parses_desktop_exec() {
        assert_eq!(
            parse_exec("foo --name 'two words' %U"),
            ["foo", "--name", "two words"]
        );
    }

    #[test]
    fn desktop_exec_preserves_explicit_empty_arguments() {
        assert_eq!(
            parse_exec("foo --name \"\" --safe '' %U"),
            ["foo", "--name", "", "--safe", ""]
        );
        assert_eq!(parse_exec("foo \"\""), ["foo", ""]);
        assert_eq!(parse_exec("foo a\"\"b  "), ["foo", "ab"]);
        assert_eq!(parse_exec("foo \\"), ["foo"]);
        assert_eq!(parse_exec("foo tail\\"), ["foo", "tail"]);
        assert_eq!(parse_exec("foo \""), ["foo"]);
        assert_eq!(parse_exec("foo '"), ["foo"]);
        assert_eq!(
            parse_exec(r#"foo two\ words \"quoted\" "a\\b" %f %U --safe"#),
            ["foo", "two words", "\"quoted\"", "a\\b", "--safe"]
        );
    }

    #[test]
    fn desktop_exec_decodes_string_escapes_before_quoting() {
        assert_eq!(
            parse_exec(r"wine C:\\\\windows\\\\start.exe /Unix /w/c:/Start\\ Menu/Foo.lnk"),
            [
                "wine",
                r"C:\windows\start.exe",
                "/Unix",
                "/w/c:/Start Menu/Foo.lnk"
            ]
        );
        assert_eq!(
            parse_exec(r#"sh -c "echo \\\\ \\$HOME""#),
            ["sh", "-c", r"echo \ $HOME"]
        );
        assert_eq!(parse_exec(r#"foo "a\sb""#), ["foo", "a b"]);
        // Unquoted, the decoded space separates arguments, as in GLib.
        assert_eq!(parse_exec(r"foo a\sb"), ["foo", "a", "b"]);
        assert_eq!(parse_exec(r"foo 'it\\s'"), ["foo", r"it\s"]);
    }

    #[test]
    fn desktop_scan_honors_file_id_overrides_before_display_names() {
        let root = std::env::temp_dir().join(format!(
            "jwm-desktop-overrides-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let user = root.join("user");
        let system = root.join("system");
        for dir in [&user, &system, &user.join("nested"), &system.join("other")] {
            fs::create_dir_all(dir).unwrap();
        }
        let application =
            |name: &str, command: &str| format!("[Desktop Entry]\nName={name}\nExec={command}\n");
        for (file, body) in [
            (
                user.join("hidden.desktop"),
                "[Desktop Entry]\nHidden=true\n".into(),
            ),
            (
                system.join("hidden.desktop"),
                application("Hidden system app", "hidden"),
            ),
            (
                user.join("quiet.desktop"),
                "[Desktop Entry]\nNoDisplay=true\n".into(),
            ),
            (
                system.join("quiet.desktop"),
                application("Quiet system app", "quiet"),
            ),
            (
                user.join("rename.desktop"),
                application("User name", "user-command"),
            ),
            (
                system.join("rename.desktop"),
                application("Old name", "old-command"),
            ),
            (
                user.join("nested/tool.desktop"),
                application("Nested user", "nested-user"),
            ),
            (
                system.join("nested-tool.desktop"),
                application("Nested old", "nested-old"),
            ),
            (
                system.join("other/tool.desktop"),
                application("Other tool", "other-tool"),
            ),
            (
                user.join("invalid.desktop"),
                "[Other Group]\nHidden=true\n".into(),
            ),
            (
                system.join("invalid.desktop"),
                application("Valid fallback", "valid"),
            ),
        ] {
            fs::write(file, body).unwrap();
        }
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut budget = ApplicationScanBudget::default();
        scan_desktop_dir(&user, &mut entries, &mut seen, &mut budget, &[]);
        scan_desktop_dir(&system, &mut entries, &mut seen, &mut budget, &[]);
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["Nested user", "Other tool", "User name", "Valid fallback"]
        );
        assert_eq!(entries[2].command, ["user-command"]);
        assert_eq!(budget.desktop_ids.len(), 6);
        assert_eq!(budget.desktop_files, 11);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn application_roots_use_absolute_user_fallback_and_default_system_paths() {
        let home = Path::new("/home/launcher-user");
        let defaults = [
            home.join(".local/share/applications"),
            PathBuf::from("/usr/local/share/applications"),
            PathBuf::from("/usr/share/applications"),
        ];
        for data_home in [None, Some(Path::new("")), Some(Path::new("relative/data"))] {
            for data_dirs in [None, Some(OsStr::new(""))] {
                assert_eq!(
                    application_data_roots(data_home, Some(home), data_dirs),
                    defaults
                );
            }
        }
        for home in [None, Some(Path::new("")), Some(Path::new("relative/home"))] {
            assert_eq!(
                application_data_roots(Some(Path::new("relative/data")), home, None),
                defaults[1..],
            );
        }
        assert_eq!(
            application_data_roots(
                Some(Path::new("/custom/data")),
                Some(home),
                Some(OsStr::new(
                    "relative::/system/data:/custom/data:/system/data:/last"
                )),
            ),
            [
                PathBuf::from("/custom/data/applications"),
                PathBuf::from("/system/data/applications"),
                PathBuf::from("/last/applications"),
            ],
        );
    }

    #[test]
    fn application_roots_keep_native_paths_and_bound_unique_directories() {
        use std::os::unix::ffi::OsStrExt as _;

        let native = OsStr::from_bytes(b"/native/\xff:/other");
        assert_eq!(
            application_data_roots(None, None, Some(native)),
            [
                PathBuf::from(OsStr::from_bytes(b"/native/\xff/applications")),
                PathBuf::from("/other/applications"),
            ],
        );
        let mut directories = vec!["relative".to_string(); MAX_APPLICATION_ROOTS];
        directories.extend(vec!["/repeated".to_string(); MAX_APPLICATION_ROOTS]);
        directories.extend((0..MAX_APPLICATION_ROOTS).map(|index| format!("/data/{index}")));
        let directories = directories.join(":");
        let roots = application_data_roots(None, None, Some(OsStr::new(&directories)));
        assert_eq!(roots.len(), MAX_APPLICATION_ROOTS);
        assert_eq!(roots[0], Path::new("/repeated/applications"));
        assert_eq!(
            roots.last().unwrap(),
            &PathBuf::from(format!("/data/{}/applications", MAX_APPLICATION_ROOTS - 2)),
        );
    }

    #[test]
    fn desktop_catalog_preserves_exact_notes_identity() {
        let root = std::env::temp_dir().join(format!(
            "jwm-desktop-identity-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("org.jwm.Notes.desktop"),
            include_str!("../../../crates/jwm_apps/dist/org.jwm.Notes.desktop"),
        )
        .unwrap();
        fs::write(
            root.join("org.example.Second.desktop"),
            "[Desktop Entry]\nName=Another Notes\nExec=other-notes\n[Desktop Action Test]\nStartupWMClass=org.jwm.Notes\n",
        ).unwrap();
        let mut entries = Vec::new();
        scan_desktop_dir(
            &root,
            &mut entries,
            &mut HashSet::new(),
            &mut ApplicationScanBudget::default(),
            &[],
        );
        assert_eq!(entries.len(), 2);
        let notes = entries
            .iter()
            .find(|entry| entry.name == "JWM Notes")
            .unwrap();
        assert_eq!(notes.desktop_id.as_deref(), Some("org.jwm.Notes"));
        assert_eq!(notes.startup_wm_class.as_deref(), Some("org.jwm.Notes"));
        assert_eq!(notes.command.first().map(String::as_str), Some("jwm-notes"));
        let decoy = entries
            .iter()
            .find(|entry| entry.name == "Another Notes")
            .unwrap();
        assert_eq!(decoy.desktop_id.as_deref(), Some("org.example.Second"));
        assert_eq!(decoy.startup_wm_class, None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_desktop_commands_do_not_claim_display_names() {
        let root = std::env::temp_dir().join(format!(
            "jwm-invalid-exec-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let user = root.join("user");
        let system = root.join("system");
        fs::create_dir_all(&user).unwrap();
        fs::create_dir_all(&system).unwrap();
        for (index, exec) in ["broken %z", "\"\" --flag", "%f", "   "].iter().enumerate() {
            fs::write(
                user.join(format!("broken-{index}.desktop")),
                format!("[Desktop Entry]\nName=App {index}\nExec={exec}\n"),
            )
            .unwrap();
            // The higher-priority file still owns its ID, including when its
            // command is invalid. Only a distinct ID may reuse the name.
            fs::write(
                system.join(format!("broken-{index}.desktop")),
                format!("[Desktop Entry]\nName=Old app {index}\nExec=old-app\n"),
            )
            .unwrap();
            fs::write(
                system.join(format!("valid-{index}.desktop")),
                format!("[Desktop Entry]\nName=App {index}\nExec=valid-app \"\"\n"),
            )
            .unwrap();
        }
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut budget = ApplicationScanBudget::default();
        scan_desktop_dir(&user, &mut entries, &mut seen, &mut budget, &[]);
        assert!(entries.is_empty());
        assert!(seen.is_empty());
        scan_desktop_dir(&system, &mut entries, &mut seen, &mut budget, &[]);
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["App 0", "App 1", "App 2", "App 3"],
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.command == ["valid-app", ""])
        );
        assert_eq!(budget.desktop_ids.len(), 8);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn desktop_scan_skips_symlink_loops_and_oversized_entries() {
        let root = std::env::temp_dir().join(format!(
            "jwm-desktop-scan-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            nested.join("valid.desktop"),
            "[Desktop Entry]\nName=Bounded App\nExec=bounded-app --safe\n",
        )
        .unwrap();
        std::fs::File::create(root.join("oversized.desktop"))
            .unwrap()
            .set_len(MAX_DESKTOP_FILE_BYTES + 1)
            .unwrap();
        std::os::unix::fs::symlink(&root, nested.join("loop")).unwrap();

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut budget = ApplicationScanBudget::default();
        scan_desktop_dir(&root, &mut entries, &mut seen, &mut budget, &[]);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Bounded App");
        assert_eq!(entries[0].command, ["bounded-app", "--safe"]);
        assert_eq!(budget.directories, 2);
        assert_eq!(budget.directory_entries, 4);
        assert_eq!(budget.desktop_files, 2);
        assert!(budget.desktop_bytes < MAX_DESKTOP_FILE_BYTES);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_desktop_bytes_still_consume_the_global_read_budget() {
        let path = std::env::temp_dir().join(format!(
            "jwm-invalid-desktop-{}-{:016x}.desktop",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::write(&path, [0xff; 8]).unwrap();
        let mut budget = ApplicationScanBudget::default();

        assert!(read_desktop_file(&path, &mut budget).is_none());
        assert_eq!(budget.desktop_files, 1);
        assert_eq!(budget.desktop_bytes, 8);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn non_executable_path_entry_does_not_hide_a_later_program() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!(
            "jwm-path-scan-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let shadow = first.join("bounded-tool");
        let executable = second.join("bounded-tool");
        std::fs::write(&shadow, b"not executable").unwrap();
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        scan_path_applications(&path, &mut entries, &mut seen);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "bounded-tool");
        assert_eq!(entries[0].command, ["bounded-tool"]);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn application_catalog_refresh_uses_a_monotonic_ttl() {
        let now = Instant::now();
        assert!(application_catalog_is_stale(None, now));
        assert!(!application_catalog_is_stale(Some(now), now));

        let almost_expired = now
            .checked_sub(APPLICATION_CATALOG_TTL - Duration::from_nanos(1))
            .unwrap();
        assert!(!application_catalog_is_stale(Some(almost_expired), now));

        let expired = now.checked_sub(APPLICATION_CATALOG_TTL).unwrap();
        assert!(application_catalog_is_stale(Some(expired), now));

        let future = now.checked_add(Duration::from_secs(1)).unwrap();
        assert!(!application_catalog_is_stale(Some(future), now));
    }

    #[test]
    fn launch_entries_precompute_the_case_insensitive_name_sort_key() {
        let entry = LaunchEntry::new(
            "ÉDiteur".into(),
            vec!["editor".into()],
            false,
            None,
            "éditeur editor".into(),
        );
        assert_eq!(entry.sort_key, "éditeur");
    }

    #[test]
    fn launcher_overlay_parts_window_the_list_and_track_selection() {
        let entries: Vec<LaunchEntry> = (0..20)
            .map(|i| {
                let name = format!("app{i:02}");
                LaunchEntry::new(name.clone(), vec![name.clone()], false, None, name)
            })
            .collect();
        let mut state = SystemUiState::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: entries.into(),
            windows: Vec::new(),
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            usage: crate::jwm::features::launcher::UsageStore::default(),
            inline: None,
            indexing: false,
            restore_targets: None,
        };
        state.refresh_matches();

        let parts = state.overlay_parts();
        assert_eq!(parts.title, "\u{f135}  Applications");
        assert_eq!(parts.query.as_deref(), Some(""));
        assert_eq!(parts.items.len(), 12);
        assert_eq!(parts.items[0], "app00");
        assert_eq!(parts.selected, Some(0));
        assert!(parts.hint.contains("Enter"));

        // Move past the visible window: the list scrolls and the highlighted
        // row stays inside the visible slice.
        for _ in 0..14 {
            state.move_selection(1);
        }
        let parts = state.overlay_parts();
        assert_eq!(parts.items.len(), 12);
        assert_eq!(parts.items[0], "app03");
        assert_eq!(parts.selected, Some(11));
        assert_eq!(parts.items[11], "app14");

        assert!(state.page_selection(1));
        assert_eq!(state.selected_launch().unwrap().id, "app19");
        assert!(state.jump_selection(false));
        assert_eq!(state.selected_launch().unwrap().id, "app00");
        assert!(state.jump_selection(true));
        assert_eq!(state.selected_launch().unwrap().id, "app19");
        assert!(state.page_selection(-1));
        assert_eq!(state.selected_launch().unwrap().id, "app07");
    }

    fn launcher_with(names: &[(&str, bool)], usage: &str) -> SystemUiState {
        launcher_with_windows(names, &[], usage)
    }

    fn launcher_with_windows(
        names: &[(&str, bool)],
        windows: &[crate::jwm::features::launcher::WindowEntry],
        usage: &str,
    ) -> SystemUiState {
        let entries: Vec<LaunchEntry> = names
            .iter()
            .map(|(name, terminal)| {
                LaunchEntry::new(
                    (*name).to_string(),
                    vec![(*name).to_string()],
                    *terminal,
                    None,
                    name.to_lowercase(),
                )
            })
            .collect();
        let mut state = SystemUiState::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: entries.into(),
            windows: windows.to_vec(),
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            usage: crate::jwm::features::launcher::UsageStore::parse(usage),
            inline: None,
            indexing: false,
            restore_targets: None,
        };
        state.refresh_matches();
        state
    }

    #[test]
    fn launcher_split_actions_share_rows_details_and_activation_identity() {
        use super::super::launcher::SplitLayoutAction;
        for (query, action) in [
            ("restore split", SplitLayoutAction::Restore),
            ("恢复分屏", SplitLayoutAction::Restore),
            ("save split", SplitLayoutAction::Save),
            ("保存分屏", SplitLayoutAction::Save),
            ("forget split", SplitLayoutAction::Forget),
            ("忘记分屏", SplitLayoutAction::Forget),
        ] {
            let mut state = launcher_with(&[("restore", false), ("save", false)], "");
            for ch in query.chars() {
                state.push_char(ch);
            }
            assert_eq!(state.selected_split_layout(), Some(action));
            assert_eq!(state.launcher_detail().unwrap().title, action.label());
            assert!(state.overlay_parts().items[0].contains(action.label()));
            assert!(state.selected_launch().is_none());
            assert!(state.launcher_command().is_none());
            state.set_launcher_entries(Arc::from([]));
            assert_eq!(state.selected_split_layout(), Some(action));
        }
        let mut state = launcher_with(&[], "");
        for ch in "split".chars() {
            state.push_char(ch);
        }
        assert_eq!(
            state.selected_split_layout(),
            Some(SplitLayoutAction::Restore)
        );
        state.move_selection(1);
        assert_eq!(state.selected_split_layout(), Some(SplitLayoutAction::Save));
        assert!(
            !state
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("Forget"))
        );
    }

    #[test]
    fn launcher_control_results_use_cached_availability_aliases_and_safe_values() {
        use ControlKind::*;
        let hub = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            brightness: Some(72),
            audio_output: Some("private-device-id"),
            resources: Some(&crate::jwm::features::ResourceState {
                net_present: true,
                ..Default::default()
            }),
            status_bar: Some(BarControls {
                monitor: 0,
                position: xbar_core::placement::BarEdge::Top,
                thickness: 40,
                padding: 6,
            }),
            ..Default::default()
        });
        let controls = hub.launcher_controls();
        let search = |query: &str| {
            let mut launcher = launcher_with(&[], "");
            launcher.set_launcher_controls(controls.clone());
            for ch in query.chars() {
                launcher.push_char(ch);
            }
            launcher
        };
        for (query, kind, value) in [
            ("settings: dnd", DoNotDisturb, "Off"),
            ("设置：勿扰", DoNotDisturb, "Off"),
            ("设置：亮度", Brightness, "72%"),
            ("settings: bar size", BarThickness, "40 px"),
            ("设置：状态栏大小", BarThickness, "40 px"),
            ("settings: output", AudioOutput, "playback device"),
        ] {
            let mut launcher = search(query);
            assert_eq!(launcher.selected_launcher_control(), Some(kind), "{query}");
            let detail = launcher.launcher_detail().unwrap();
            assert_eq!(detail.category, "Control Center");
            assert!(detail.body.contains(value), "{query}: {}", detail.body);
            assert!(!detail.body.contains("private-device-id"));
            assert!(launcher.overlay_parts().items[0].contains(&detail.title));
            launcher.set_launcher_entries(Arc::from([]));
            assert_eq!(launcher.selected_launcher_control(), Some(kind));
        }
        for query in [
            "dnd",
            "apps:dnd",
            "settings:private-device-id",
            "settings:bluetooth",
        ] {
            assert!(
                search(query).selected_launcher_control().is_none(),
                "{query}"
            );
        }
        assert_eq!(
            search("settings: motion").selected_setting(),
            Some(super::super::shell_hub::ShellHubRoute::Theme)
        );

        // "dnd" is also a scattered subsequence of "download".
        assert_eq!(search("settings:dnd").overlay_parts().items.len(), 1);
        assert_eq!(
            search("settings:download").selected_launcher_control(),
            Some(NetworkThroughput)
        );
        for title in ["Bar size", "Bar edge", "Bar margin"] {
            assert!(
                search("settings:bar")
                    .overlay_parts()
                    .items
                    .iter()
                    .any(|row| row.contains(title))
            );
        }

        let mut launcher = search("设置：亮度");
        let mut without_display = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            ..Default::default()
        });
        assert!(!without_display.focus_launcher_control(&mut launcher, Brightness));
        assert_eq!(launcher.search_query(), Some("设置：亮度"));
        assert!(launcher.set_launcher_controls(without_display.launcher_controls()));
        assert!(launcher.selected_launcher_control().is_none());
        assert!(launcher.set_launcher_controls(controls));
        assert!(launcher.selected_launcher_control().is_none());
    }

    #[test]
    fn launcher_settings_survive_async_catalog_refresh_and_use_a_typed_route() {
        let mut state = launcher_with(&[], "");
        for ch in "settings: theme".chars() {
            state.push_char(ch);
        }
        assert_eq!(
            state.selected_setting(),
            Some(super::super::shell_hub::ShellHubRoute::Theme)
        );
        assert!(state.selected_launch().is_none());
        assert!(state.overlay_parts().items[0].contains("[Setting]"));
        state.set_launcher_entries(Arc::from([]));
        assert_eq!(
            state.selected_setting(),
            Some(super::super::shell_hub::ShellHubRoute::Theme)
        );
    }

    #[test]
    fn mixed_search_keeps_literal_matches_visible_across_a_full_session_catalog() {
        use super::super::launcher::MAX_RESULTS;
        use super::super::workscenes::Workscene;
        use LauncherRow::{App, Scene, Session, Window};

        let mut state = launcher_with_windows(&[("jwm", false)], &[test_window("JWM", "")], "");
        let SystemUiState::Launcher { scenes, .. } = &mut state else {
            panic!("launcher state");
        };
        scenes.push(Workscene {
            name: "JWM".into(),
            outputs: Vec::new(),
            sessions: Vec::new(),
            applications: Vec::new(),
        });
        // Fill several batches before any literal matches are scored.
        let mut catalog = (0..3 * MAX_RESULTS)
            .map(|n| {
                serde_json::json!({
                    "session_id": format!("s-{n:04}"), "revision": 1, "title": "journal work memo"
                })
            })
            .collect::<Vec<_>>();
        state.set_agent_sessions(&serde_json::json!({"sessions": catalog}));
        for ch in "jwm".chars() {
            state.push_char(ch);
        }
        let SystemUiState::Launcher { matches, .. } = &state else {
            panic!("launcher state");
        };
        assert_eq!(matches.len(), MAX_RESULTS);
        assert_eq!(&matches[..4], &[Scene(0), Window(0), App(0), Session(0)]);
        assert_eq!(matches.last(), Some(&Session(MAX_RESULTS - 4)));

        state.move_selection(2);
        catalog[0]["title"] = "JWM".into();
        state.set_agent_sessions(&serde_json::json!({"sessions": catalog}));
        assert_eq!(state.selected_launch().unwrap().id, "jwm");
        let SystemUiState::Launcher { matches, .. } = &state else {
            panic!("launcher state");
        };
        assert_eq!(&matches[..4], &[Session(0), Scene(0), Window(0), App(0)]);
    }

    #[test]
    fn agent_refresh_preserves_application_identity_and_never_retargets_deleted_apps() {
        let mut state = launcher_with(&[("cplus", false)], "");
        for ch in "cplus".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_launch().unwrap().id, "cplus");
        state.set_agent_sessions(&serde_json::json!({"sessions":[{"session_id":"agent", "project_id":"cplus", "revision":1}]}));
        assert_eq!(state.selected_launch().unwrap().id, "cplus");
        state.set_launcher_entries(Arc::from([]));
        assert!(state.selected_launch().is_none());
        assert!(state.selected_agent_session().is_none());
        state.move_selection(1);
        assert_eq!(state.selected_agent_session().unwrap().session_id, "agent");
    }

    #[test]
    fn session_refresh_follows_the_selected_id_across_in_place_updates() {
        let mut state = launcher_with(&[], "");
        let mut data = serde_json::json!({"sessions":[
            {"session_id":"one", "revision":1}, {"session_id":"two", "revision":2}
        ]});
        state.set_agent_sessions(&data);
        state.show_agent_sessions();
        state.move_selection(1);
        assert_eq!(state.selected_agent_session().unwrap().session_id, "two");
        data["sessions"].as_array_mut().unwrap().swap(0, 1);
        data["sessions"][0]["revision"] = 3.into();
        data["sessions"][0]["pane_id"] = "moved".into();
        state.set_agent_sessions(&data);
        let selected = state.selected_agent_session().unwrap();
        assert_eq!(selected.session_id, "two");
        assert_eq!(selected.pane_id, "moved");
        assert_eq!(selected.revision, 3);
    }

    #[test]
    fn missing_agent_selection_does_not_fall_through_to_another_session() {
        let mut state = launcher_with(&[], "");
        state.set_agent_sessions(&serde_json::json!({"sessions":[
            {"session_id":"one", "revision":1}, {"session_id":"two", "revision":2}
        ]}));
        for ch in "sessions:".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_agent_session().unwrap().session_id, "one");
        state.set_agent_sessions(
            &serde_json::json!({"sessions":[{"session_id":"two", "revision":2}]}),
        );
        assert!(state.selected_agent_session().is_none());
        state.move_selection(1);
        assert_eq!(state.selected_agent_session().unwrap().session_id, "two");
    }

    #[test]
    fn shell_queries_stop_at_the_visible_input_budget() {
        let mut launcher = launcher_with(&[("alpha", false)], "");
        for _ in 0..MAX_SHELL_QUERY_CHARS + 20 {
            launcher.push_char('\u{754c}');
        }
        let SystemUiState::Launcher { query, .. } = &launcher else {
            panic!("launcher state");
        };
        assert_eq!(query.chars().count(), MAX_SHELL_QUERY_CHARS);

        let history = clipboard_history(&["alpha"]);
        let mut clipboard = SystemUiState::clipboard_picker(&history);
        for _ in 0..MAX_SHELL_QUERY_CHARS + 20 {
            clipboard.push_clipboard_query('\u{754c}', &history);
        }
        assert_eq!(
            clipboard
                .clipboard_query()
                .map(|query| query.chars().count()),
            Some(MAX_SHELL_QUERY_CHARS)
        );
    }

    #[test]
    fn an_async_catalog_keeps_the_query_and_replaces_the_indexing_row() {
        let mut state = launcher_with(&[], "");
        let SystemUiState::Launcher { indexing, .. } = &mut state else {
            unreachable!();
        };
        *indexing = true;
        assert_eq!(state.overlay_parts().items, ["  Indexing applications…"]);

        state.push_char('f');
        let entries: Arc<[LaunchEntry]> = vec![LaunchEntry::new(
            "firefox".into(),
            vec!["firefox".into()],
            false,
            None,
            "firefox web browser".into(),
        )]
        .into();
        assert!(state.set_launcher_entries(entries));

        let parts = state.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("f"));
        assert_eq!(parts.items, ["firefox"]);
        assert_eq!(
            state.selected_launch().map(|choice| choice.id).as_deref(),
            Some("firefox")
        );
    }

    #[test]
    fn a_stale_catalog_refresh_preserves_the_highlighted_row() {
        let mut state = launcher_with(&[("alpha", false), ("beta", false), ("gamma", false)], "");
        state.move_selection(1);
        assert_eq!(
            state.selected_launch().map(|choice| choice.id).as_deref(),
            Some("beta")
        );

        let refreshed: Arc<[LaunchEntry]> = ["aardvark", "alpha", "beta", "gamma"]
            .into_iter()
            .map(|name| LaunchEntry::new(name.into(), vec![name.into()], false, None, name.into()))
            .collect::<Vec<_>>()
            .into();
        assert!(state.set_launcher_entries(refreshed));

        assert_eq!(
            state.selected_launch().map(|choice| choice.id).as_deref(),
            Some("beta")
        );
    }

    #[test]
    fn a_catalog_refresh_does_not_retarget_a_highlighted_application() {
        for (desktop_id, terminal) in [("org.jwm.Other", false), ("org.jwm.Example", true)] {
            let mut state = launcher_with(&[], "");
            let mut original = LaunchEntry::new(
                "Example".into(),
                vec!["example".into()],
                false,
                None,
                "example".into(),
            );
            original.desktop_id = Some("org.jwm.Example".into());
            assert!(state.set_launcher_entries(Arc::from([original.clone()])));
            assert!(state.selected_launch().is_some());

            let mut replacement = original;
            replacement.desktop_id = Some(desktop_id.into());
            replacement.terminal = terminal;
            assert!(state.set_launcher_entries(Arc::from([replacement])));
            assert!(state.selected_launch().is_none());
            assert_eq!(state.overlay_parts().selected, None);

            state.move_selection(1);
            assert_eq!(state.selected_launch().unwrap().terminal, terminal);
        }
    }

    #[test]
    fn launcher_clones_share_the_immutable_catalog() {
        let state = launcher_with(&[("alpha", false), ("beta", false)], "");
        let cloned = state.clone();
        let SystemUiState::Launcher { entries: left, .. } = &state else {
            unreachable!();
        };
        let SystemUiState::Launcher { entries: right, .. } = &cloned else {
            unreachable!();
        };
        assert!(Arc::ptr_eq(left, right));
    }

    #[test]
    fn a_desktop_entrys_icon_key_is_parsed_but_never_required() {
        let root = std::env::temp_dir().join(format!(
            "jwm-launcher-icons-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let entry = |name: &str, icon_line: &str| {
            format!("[Desktop Entry]\nName={name}\nExec={name}\n{icon_line}\n")
        };
        std::fs::write(
            root.join("themed.desktop"),
            entry("themed", "Icon=some-theme-name"),
        )
        .unwrap();
        std::fs::write(
            root.join("absolute.desktop"),
            entry("absolute", "Icon=/usr/share/pixmaps/absolute.png"),
        )
        .unwrap();
        std::fs::write(root.join("plain.desktop"), entry("plain", "")).unwrap();
        // A localized key never supplies the icon, and an empty one neither.
        std::fs::write(
            root.join("localized.desktop"),
            entry("localized", "Icon[de]=lokales-icon\nIcon="),
        )
        .unwrap();
        // An action group's Icon is not the application's.
        std::fs::write(
            root.join("actioned.desktop"),
            &format!(
                "{}\n[Desktop Action new-window]\nIcon=action-icon\n",
                entry("actioned", "")
            ),
        )
        .unwrap();

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut budget = ApplicationScanBudget::default();
        scan_desktop_dir(&root, &mut entries, &mut seen, &mut budget, &[]);
        std::fs::remove_dir_all(&root).unwrap();

        let icon_of = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.icon.as_deref())
        };
        assert_eq!(icon_of("themed"), Some(Some("some-theme-name")));
        assert_eq!(
            icon_of("absolute"),
            Some(Some("/usr/share/pixmaps/absolute.png"))
        );
        assert_eq!(icon_of("plain"), Some(None));
        assert_eq!(icon_of("localized"), Some(None));
        assert_eq!(icon_of("actioned"), Some(None));
    }

    #[test]
    fn launcher_rows_carry_their_icons_aligned_with_the_items() {
        // Absolute Icon= paths resolve without touching the disk, so this
        // payload is deterministic on any host.
        let entries: Vec<LaunchEntry> = vec![
            LaunchEntry::new(
                "firefox".into(),
                vec!["firefox".into()],
                false,
                Some("/usr/share/pixmaps/firefox.png".into()),
                "firefox".into(),
            ),
            LaunchEntry::new(
                "terminal".into(),
                vec!["terminal".into()],
                true,
                Some("/usr/share/pixmaps/terminal.png".into()),
                "terminal".into(),
            ),
            LaunchEntry::new(
                "plain".into(),
                vec!["plain".into()],
                false,
                None,
                "plain".into(),
            ),
        ];
        let mut state = SystemUiState::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: entries.into(),
            windows: Vec::new(),
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            usage: crate::jwm::features::launcher::UsageStore::default(),
            inline: None,
            indexing: false,
            restore_targets: None,
        };
        state.refresh_matches();

        let parts = state.overlay_parts();
        let icons = parts.icons.expect("resolved icons ride the payload");
        assert_eq!(icons.len(), parts.items.len(), "one icon slot per row");
        let firefox = parts
            .items
            .iter()
            .position(|item| item == "firefox")
            .unwrap();
        assert_eq!(
            icons[firefox].as_deref(),
            Some("/usr/share/pixmaps/firefox.png")
        );
        let terminal = parts
            .items
            .iter()
            .position(|item| item == "terminal  \u{f120}")
            .unwrap();
        assert_eq!(
            icons[terminal].as_deref(),
            Some("/usr/share/pixmaps/terminal.png"),
            "the terminal glyph stays in the text; the icon is additive"
        );
        let plain = parts.items.iter().position(|item| item == "plain").unwrap();
        assert_eq!(icons[plain], None, "no icon resolved: no hole either");
        // The row text itself is byte-identical to a build without icons.
        assert!(!parts.items.iter().any(|item| item.contains(".png")));
    }

    #[test]
    fn a_launcher_without_any_icon_carries_no_icon_payload() {
        let state = launcher_with(&[("alpha", false), ("beta", false)], "");
        let parts = state.overlay_parts();
        assert_eq!(parts.icons, None, "the text-only layout is untouched");
    }

    #[test]
    fn the_calculator_and_the_empty_list_carry_no_icons() {
        let mut state = launcher_with(&[("alpha", false)], "");
        for ch in "1+1".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().icons, None);

        let mut state = launcher_with(&[("alpha", false)], "");
        for ch in "zzz".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().items, ["  No matching applications"]);
        assert_eq!(state.overlay_parts().icons, None);
    }

    #[test]
    fn the_switchers_icons_follow_its_scroll_window_and_a_removed_row() {
        let rows: Vec<ListRow> = (0..20u64)
            .map(|n| ListRow {
                key: n.to_string(),
                text: format!("window {n}"),
                data: RowData::WindowSwitcher {
                    window: n,
                    client_key: Default::default(),
                },
            })
            .collect();
        let icons: Vec<Option<String>> = (0..20)
            .map(|n| (n % 2 == 0).then(|| format!("/icons/app{n}.png")))
            .collect();
        let mut panel = SystemUiState::window_switcher_with_icons(rows, icons, 15);

        // The visible window is 12 rows ending at the selection (15): rows
        // 4..=15, and the payload slice aligns with the items.
        let parts = panel.overlay_parts();
        assert_eq!(parts.items.len(), 12);
        let payload = parts.icons.expect("the switcher carries icons");
        assert_eq!(payload.len(), parts.items.len());
        for (index, item) in parts.items.iter().enumerate() {
            let row_number: usize = item.strip_prefix("window ").unwrap().parse().unwrap();
            assert_eq!(
                payload[index],
                (row_number % 2 == 0).then(|| format!("/icons/app{row_number}.png")),
                "row {item} carries its own icon"
            );
        }

        // Deleting the selected row drops its icon with it: no misalignment.
        assert!(panel.remove_selected_switcher_row().is_some());
        let parts = panel.overlay_parts();
        let payload = parts.icons.unwrap();
        assert_eq!(payload.len(), parts.items.len());
        assert!(
            !parts.items.iter().any(|item| item == "window 15"),
            "the row is gone"
        );
        assert!(
            !payload
                .iter()
                .flatten()
                .any(|path| path == "/icons/app15.png"),
            "its icon went with it"
        );

        // A list with nothing resolved carries no payload at all.
        let rows: Vec<ListRow> = (0..3u64)
            .map(|n| ListRow {
                key: n.to_string(),
                text: format!("window {n}"),
                data: RowData::WindowSwitcher {
                    window: n,
                    client_key: Default::default(),
                },
            })
            .collect();
        let panel = SystemUiState::window_switcher_with_icons(rows, vec![None, None, None], 0);
        assert_eq!(panel.overlay_parts().icons, None);
    }

    #[test]
    fn the_notification_center_carries_no_icon_payload() {
        let mut center = crate::jwm::features::NotificationCenter::new();
        center.push(
            &crate::jwm::features::notifications::NotificationRequest {
                // A sender name with whitespace is not even a lookup key for
                // the icon resolver, so this row deterministically resolves
                // to nothing on any host — and a list where nothing resolved
                // keeps the text-only payload it has always had.
                app: "not an application".into(),
                summary: "New mail".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        let panel = SystemUiState::notification_center(&center, 1_000);
        let parts = panel.overlay_parts();
        assert!(!parts.items.is_empty());
        assert_eq!(parts.icons, None);
    }

    #[test]
    fn a_sender_name_that_cannot_be_a_desktop_id_is_not_even_looked_up() {
        // App names are free-form sender strings; the resolver rejects
        // anything that is not a single bounded path component before it
        // would walk a directory, so these answers hold on any host.
        assert_eq!(notification_row_icon(""), None);
        assert_eq!(notification_row_icon("   "), None);
        assert_eq!(notification_row_icon("not an application"), None);
        assert_eq!(notification_row_icon("path/like"), None);
        assert_eq!(notification_row_icon(&"x".repeat(128)), None);
    }

    #[test]
    fn the_notification_centers_icons_align_with_its_rows() {
        let mut center = crate::jwm::features::NotificationCenter::new();
        for (index, app) in ["not an application", "path/like", ""].iter().enumerate() {
            center.push(
                &crate::jwm::features::notifications::NotificationRequest {
                    app: (*app).into(),
                    summary: format!("n{index}"),
                    ..Default::default()
                },
                1_000 + index as u64,
                false,
            );
        }
        let panel = SystemUiState::notification_center(&center, 2_000);
        let SystemUiState::ListPanel {
            rows, row_icons, ..
        } = &panel
        else {
            panic!("the notification center is a list panel");
        };
        // The band contract is index alignment: one icon slot per row, newest
        // first, a `None` for every sender the resolver cannot name — which,
        // for free-form app names, is the common case.
        assert_eq!(row_icons.len(), rows.len());
        assert!(row_icons.iter().all(Option::is_none), "{row_icons:?}");
        assert_eq!(panel.overlay_parts().icons, None);
    }

    #[test]
    fn the_notification_centers_icons_follow_the_strip_and_a_dismissed_row() {
        use crate::jwm::features::notifications::NotificationAction;

        let row = |id: u32, actions: Vec<NotificationAction>| ListRow {
            key: id.to_string(),
            text: format!("notification {id}"),
            data: RowData::Notification {
                id,
                sender: None,
                actions,
                cursor: 0,
            },
        };
        let rows: Vec<ListRow> = (0..20u32)
            .map(|id| {
                // The selected row offers actions, so its strip line is drawn.
                let actions = if id == 15 {
                    vec![NotificationAction {
                        key: "open".into(),
                        label: "Open".into(),
                    }]
                } else {
                    Vec::new()
                };
                row(id, actions)
            })
            .collect();
        let icons: Vec<Option<String>> = (0..20u32)
            .map(|id| (id % 2 == 0).then(|| format!("/icons/app{id}.png")))
            .collect();
        let mut panel = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows,
            row_icons: icons,
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 15,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: String::new(),
        };

        // The window shows 14 rows ending at the selection: rows 2..=15,
        // then the action strip as the last line — one icon slot per line,
        // the strip's a `None`.
        let parts = panel.overlay_parts();
        assert_eq!(parts.items.len(), 15);
        let payload = parts.icons.expect("resolved icons ride the payload");
        assert_eq!(payload.len(), parts.items.len());
        for (index, item) in parts.items.iter().take(14).enumerate() {
            let row_number: u32 = item.strip_prefix("notification ").unwrap().parse().unwrap();
            assert_eq!(
                payload[index],
                (row_number % 2 == 0).then(|| format!("/icons/app{row_number}.png")),
                "row {item} carries its own icon"
            );
        }
        assert_eq!(payload[14], None, "the action strip is not a row");

        // Dismissing the selected notification drops its icon with it.
        panel.remove_notification(15);
        let parts = panel.overlay_parts();
        let payload = parts.icons.expect("icons survive a dismissal");
        assert!(
            !parts.items.iter().any(|item| item == "notification 15"),
            "the row is gone"
        );
        assert!(
            !payload
                .iter()
                .flatten()
                .any(|path| path == "/icons/app15.png"),
            "its icon went with it"
        );
        // Every surviving row still carries its own icon: alignment held.
        for (index, item) in parts.items.iter().enumerate() {
            let Some(number) = item
                .strip_prefix("notification ")
                .and_then(|number| number.parse::<u32>().ok())
            else {
                continue;
            };
            assert_eq!(
                payload[index],
                (number % 2 == 0).then(|| format!("/icons/app{number}.png")),
                "row {item} carries its own icon"
            );
        }

        // Clear-all empties the icons with the rows: a rebuilt panel starts
        // from nothing, never from a stale band.
        panel.clear_notifications();
        let SystemUiState::ListPanel { row_icons, .. } = &panel else {
            panic!("still the notification center");
        };
        assert!(row_icons.is_empty());
        assert_eq!(panel.overlay_parts().icons, None);
    }

    #[test]
    fn removing_a_row_above_the_selection_keeps_the_highlight_on_its_notification() {
        use crate::jwm::features::notifications::NotificationAction;

        let row = |id: u32| ListRow {
            key: id.to_string(),
            text: format!("notification {id}"),
            data: RowData::Notification {
                id,
                sender: None,
                actions: vec![
                    NotificationAction {
                        key: "default".into(),
                        label: "Open".into(),
                    },
                    NotificationAction {
                        key: "later".into(),
                        label: "Later".into(),
                    },
                ],
                cursor: 0,
            },
        };
        // Newest first: [N3, N2, N1], with N2 highlighted on its "Later" button.
        let mut panel = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Notifications(Default::default()),
            rows: vec![row(3), row(2), row(1)],
            row_icons: vec![None, None, None],
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected: 1,
            message: String::new(),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: String::new(),
        };
        panel.move_notification_action(1);
        assert_eq!(
            panel.selected_notification(),
            Some((2, Some("later".to_string())))
        );

        // N3's app withdraws it: the rows below slide up, the highlight
        // follows N2 instead of landing on N1.
        panel.remove_notification(3);
        assert_eq!(
            panel.selected_notification(),
            Some((2, Some("later".to_string()))),
            "Return must still act on the notification the user picked"
        );

        // Removing a row below the selection leaves it alone.
        panel.remove_notification(1);
        assert_eq!(
            panel.selected_notification(),
            Some((2, Some("later".to_string())))
        );

        // Removing the selected row itself hands the slot to what is left.
        panel.remove_notification(2);
        assert_eq!(panel.selected_notification(), None);
        let SystemUiState::ListPanel {
            rows,
            row_icons,
            selected,
            ..
        } = &panel
        else {
            panic!("still the notification center");
        };
        assert!(rows.is_empty());
        assert!(row_icons.is_empty());
        assert_eq!(*selected, 0);
    }

    #[test]
    fn launcher_command_has_one_click_target_and_no_hidden_window_or_session() {
        let mut state = launcher_with_windows(
            &[("editor", false)],
            &[test_window("editor report", "editor")],
            "",
        );
        state.set_agent_sessions(&serde_json::json!({"sessions":[
            {"session_id":"agent","project_id":"editor report","revision":1}
        ]}));
        for ch in "editor report".chars() {
            state.push_char(ch);
        }
        state.move_selection(1);
        let parts = state.overlay_parts();
        assert!(parts.title.contains("Command"));
        assert_eq!(parts.items.len(), 1);
        assert_eq!(parts.selected, Some(0));
        assert_eq!(parts.scroll, None);
        assert_eq!(parts.icons, None);
        assert_eq!(state.select_visible_row(0), Some(false));
        assert_eq!(state.visible_row_target(1), None);
        assert_eq!(state.launcher_command().unwrap(), ["editor", "report"]);
        assert!(state.selected_window().is_none());
        assert!(state.selected_agent_session().is_none());
        assert!(state.selected_launch().is_none());

        state.set_launcher_entries(Arc::from([]));
        assert_eq!(state.launcher_command(), None);
        assert_eq!(state.selected_window(), None);
        assert_eq!(state.visible_row_target(0), None);
        assert!(state.overlay_parts().items[0].contains("no longer available"));
        state.backspace();
        assert!(state.selected_agent_session().is_some());
    }

    #[test]
    fn launcher_explicit_command_hints_never_activate_a_matching_window() {
        for (query, hint) in [
            (">", "Type a program"),
            ("> editor '", "quoted"),
            ("> editor \\", "escape"),
            ("> missing", "not found"),
        ] {
            let mut state =
                launcher_with_windows(&[("editor", false)], &[test_window(query, "editor")], "");
            for ch in query.chars() {
                state.push_char(ch);
            }
            let parts = state.overlay_parts();
            assert!(parts.items[0].contains(hint), "{query}: {parts:?}");
            assert_eq!(parts.selected, None);
            assert!(state.launcher_command().is_none());
            assert!(state.selected_window().is_none());
            assert_eq!(state.select_visible_row(0), None);
        }
    }

    #[test]
    fn launcher_pin_move_swaps_only_current_matches_and_preserves_the_selected_app() {
        use crate::backend::api::{LauncherScope, PinMove};
        let mut state = launcher_with(
            &[
                ("Music", false),
                ("Calendar", false),
                ("Studio Music", false),
            ],
            "",
        );
        for i in [1, 1, 2] {
            assert!(state.toggle_launcher_pin(Some(i), |_| Ok(())).unwrap());
        }
        assert!(state.launcher_pin_moves().is_none());
        assert!(state.set_launcher_scope(LauncherScope::Pinned));
        assert_eq!(
            state.overlay_parts().items,
            ["★  Studio Music", "★  Calendar", "★  Music"]
        );
        let stale = state.launcher_pin_moves().unwrap()[1].unwrap();
        for ch in "music".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().items, ["★  Studio Music", "★  Music"]);
        assert!(!state.move_launcher_pin(stale, |_| unreachable!()).unwrap());
        let down = PinMove { from: 0, to: 2 };
        assert_eq!(state.launcher_pin_moves(), Some([None, Some(down)]));
        assert!(
            state
                .move_launcher_pin(down, |_| Err(std::io::Error::other("read-only")))
                .is_err()
        );
        assert_eq!(state.overlay_parts().selected, Some(0));
        assert!(state.move_launcher_pin(down, |_| Ok(())).unwrap());
        assert_eq!(state.selected_launch().unwrap().id, "Studio Music");
        assert_eq!(state.overlay_parts().selected, Some(1));
        assert_eq!(
            state.launcher_pin_moves(),
            Some([Some(PinMove { from: 2, to: 0 }), None])
        );
        assert!(!state.move_launcher_pin(down, |_| unreachable!()).unwrap());
        for _ in "music".chars() {
            state.backspace();
        }
        assert_eq!(
            state.overlay_parts().items,
            ["★  Music", "★  Calendar", "★  Studio Music"]
        );
        state.toggle_launcher_pin(None, |_| Ok(())).unwrap();
        assert!(state.launcher_pin_moves().is_none());
    }

    #[test]
    fn launcher_pins_follow_the_clicked_app_and_clear_removed_selection() {
        use crate::backend::api::LauncherScope::Pinned;
        let mut state = launcher_with(&[("Calendar", false), ("Editor", false)], "20 1 Calendar");
        assert_eq!(state.selected_launch().unwrap().id, "Calendar");
        assert!(state.toggle_launcher_pin(Some(1), |_| Ok(())).unwrap());
        assert_eq!(state.selected_launch().unwrap().id, "Editor");
        let parts = state.overlay_parts();
        assert_eq!(parts.selected, Some(0));
        assert_eq!(parts.items[0], "★  Editor");
        assert!(parts.hint.contains("Ctrl+P unpin"));
        assert!(state.toggle_launcher_pin(Some(1), |_| Ok(())).unwrap());
        assert_eq!(state.selected_launch().unwrap().id, "Calendar");
        assert!(state.set_launcher_scope(Pinned));
        assert_eq!(state.search_query(), Some("pinned:"));
        assert_eq!(state.overlay_parts().items.len(), 2);
        assert!(state.toggle_launcher_pin(None, |_| Ok(())).unwrap());
        assert_eq!(state.overlay_parts().items, ["★  Editor"]);
        assert_eq!(state.overlay_parts().selected, None);
        assert!(!state.overlay_parts().hint.contains("Enter"));
        assert!(state.selected_launch().is_none());
        assert!(!state.toggle_launcher_pin(None, |_| unreachable!()).unwrap());
        state.move_selection(1);
        assert_eq!(state.selected_launch().unwrap().id, "Editor");
        assert!(state.set_launcher_entries(Arc::from([])));
        assert!(state.selected_launch().is_none());
        assert!(
            !state
                .toggle_launcher_pin(Some(0), |_| unreachable!())
                .unwrap()
        );
        assert!(state.overlay_parts().items[0].contains("Right-click"));
    }

    #[test]
    fn launcher_pin_removal_beyond_the_result_limit_requires_a_new_selection() {
        use super::super::launcher::MAX_RESULTS;
        use crate::backend::api::LauncherScope;

        let names: Vec<_> = (0..MAX_RESULTS).map(|i| format!("App {i:03}")).collect();
        let mut catalog: Vec<_> = names.iter().map(|s| (s.as_str(), false)).collect();
        catalog.push(("Zebra", false));
        for scope in [LauncherScope::All, LauncherScope::Apps] {
            let mut state = launcher_with(&catalog, "");
            for ch in "Zebra".chars() {
                state.push_char(ch);
            }
            assert!(state.toggle_launcher_pin(None, |_| Ok(())).unwrap());
            state.clear_search_query();
            state.set_launcher_scope(scope);
            assert_eq!(state.selected_launch().unwrap().id, "Zebra");
            assert!(state.toggle_launcher_pin(None, |_| Ok(())).unwrap());
            let parts = state.overlay_parts();
            assert_eq!(parts.selected, None);
            assert_eq!(parts.scroll.unwrap().total, MAX_RESULTS);
            assert!(parts.hint.contains("select a result"));
            assert!(!parts.hint.contains("Enter"));
            assert!(state.selected_launch().is_none());
            state.move_selection(1);
            assert_eq!(state.selected_launch().unwrap().id, "App 000");
            assert!(state.overlay_parts().hint.contains("Enter"));
        }
    }

    #[test]
    fn launcher_pins_ignore_inline_answers_commands_windows_and_offscreen_rows() {
        for query in ["=1+2", "> editor", "/editor", "settings:"] {
            let mut state =
                launcher_with_windows(&[("editor", false)], &[test_window("Editor", "editor")], "");
            for ch in query.chars() {
                state.push_char(ch);
            }
            for row in [None, Some(0), Some(usize::MAX)] {
                assert!(!state.toggle_launcher_pin(row, |_| unreachable!()).unwrap());
            }
        }
        let names: Vec<_> = (0..30).map(|i| format!("App {i:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(|s| (s.as_str(), false)).collect();
        let mut state = launcher_with(&borrowed, "");
        state.scroll_list(5.0);
        assert!(!state.toggle_launcher_pin(None, |_| unreachable!()).unwrap());
        let old = state.overlay_parts();
        assert!(
            state
                .toggle_launcher_pin(Some(1), |_| Err(std::io::Error::other("read-only")))
                .is_err()
        );
        assert_eq!(state.overlay_parts().items, old.items);
        assert!(state.toggle_launcher_pin(Some(1), |_| Ok(())).unwrap());
        assert_eq!(state.selected_launch().unwrap().id, old.items[1]);
        assert_eq!(state.overlay_parts().selected, Some(0));
    }

    #[test]
    fn launcher_scope_changes_reuse_the_ranker_and_preserve_the_search() {
        use crate::backend::api::LauncherScope::{All, Apps, Sessions, Settings, Windows};
        let mut launcher =
            launcher_with_windows(&[("Editor", false)], &[test_window("Editor", "editor")], "");
        for ch in "应用：EDitor ".chars() {
            launcher.push_char(ch);
        }
        assert_eq!(launcher.launcher_scope(), Some(Apps));
        assert_eq!(launcher.selected_launch().unwrap().id, "Editor");
        assert!(!launcher.set_launcher_scope(Apps));
        assert_eq!(launcher.search_query(), Some("应用：EDitor "));
        assert!(launcher.set_launcher_scope(Windows));
        assert_eq!(launcher.search_query(), Some("/EDitor "));
        assert!(launcher.selected_window().is_some());
        assert!(launcher.selected_launch().is_none());
        assert!(launcher.set_launcher_scope(Sessions));
        assert_eq!(launcher.overlay_parts().selected, None);
        assert_eq!(launcher.launcher_scope(), Some(Sessions));
        assert!(launcher.set_launcher_scope(All));
        assert_eq!(launcher.search_query(), Some("EDitor "));
        assert!(launcher.selected_window().is_some());
        launcher.clear_search_query();
        assert!(launcher.set_launcher_scope(Settings));
        assert_eq!(launcher.search_query(), Some("settings:"));
        assert!(launcher.selected_setting().is_some());
        launcher.clear_search_query();
        assert_eq!(launcher.launcher_scope(), Some(All));
    }

    #[test]
    fn launcher_scope_changes_protect_inline_actions_restore_and_the_query_limit() {
        use crate::backend::api::LauncherScope;
        for query in ["=1+2", "> ", "> alpha"] {
            let mut launcher = launcher_with(&[("alpha", false)], "");
            for ch in query.chars() {
                launcher.push_char(ch);
            }
            assert_eq!(launcher.launcher_scope(), None);
            assert!(!launcher.set_launcher_scope(LauncherScope::Windows));
            assert_eq!(launcher.search_query(), Some(query));
        }
        let mut restore = SystemUiState::open_restore_preview(Vec::new(), Vec::new());
        assert!(!restore.set_launcher_scope(LauncherScope::Apps));
        let mut launcher = launcher_with(&[], "");
        let query = "界".repeat(MAX_SHELL_QUERY_CHARS - 1);
        for ch in query.chars() {
            launcher.push_char(ch);
        }
        assert!(!launcher.set_launcher_scope(LauncherScope::Apps));
        assert!(launcher.set_launcher_scope(LauncherScope::Windows));
        assert_eq!(launcher.search_query().unwrap(), format!("/{query}"));
        assert!(launcher.set_launcher_scope(LauncherScope::All));
        assert_eq!(launcher.search_query(), Some(query.as_str()));
    }

    #[test]
    fn launcher_app_filters_never_retarget_a_removed_pin_or_an_incomplete_edit() {
        let mut state = launcher_with(&[("Editor", false), ("Edit beta", false)], "");
        for ch in "apps: is:unpinned name:edit".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().items.len(), 2);
        assert!(state.toggle_launcher_pin(Some(1), |_| Ok(())).unwrap());
        assert_eq!(state.overlay_parts().items, ["Edit beta"]);
        assert!(state.selected_launch().is_none());
        state.move_selection(1);
        assert_eq!(state.selected_launch().unwrap().id, "Edit beta");
        for ch in " -name:".chars() {
            state.push_char(ch);
        }
        assert!(state.selected_launch().is_none());
        assert!(state.launcher_command().is_none());
        assert_eq!(state.visible_row_target(0), None);
        assert_eq!(state.select_launcher_shortcut(0), None);
        assert!(state.overlay_parts().hint.contains("name:editor"));
        assert!(!state.toggle_launcher_pin(None, |_| unreachable!()).unwrap());
        for ch in "draft".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_launch().unwrap().id, "Edit beta");
    }

    #[test]
    fn launcher_scoped_search_bypasses_command_recognition_and_other_providers() {
        let mut state = launcher_with_windows(
            &[("editor", false), ("Report Editor", false)],
            &[test_window("editor report", "editor")],
            "",
        );
        for ch in "应用：editor report".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().items, ["Report Editor"]);
        assert_eq!(state.selected_launch().unwrap().id, "Report Editor");
        assert!(state.launcher_command().is_none());
        state.show_agent_sessions();
        assert_eq!(
            state.overlay_parts().items,
            ["  No matching agent sessions"]
        );
        assert!(state.selected_launch().is_none());
        assert_eq!(state.visible_row_target(0), None);
    }

    #[test]
    fn launcher_async_catalog_cannot_turn_a_window_selection_into_a_command() {
        let mut state = launcher_with_windows(&[], &[test_window("editor report", "editor")], "");
        for ch in "editor report".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_window(), Some(42));
        let entry = LaunchEntry::new(
            "editor".into(),
            vec!["editor".into()],
            false,
            None,
            "editor".into(),
        );
        state.set_launcher_entries(Arc::from([entry]));
        assert_eq!(state.selected_window(), Some(42));
        assert!(state.launcher_command().is_none());
        state.push_char('s');
        assert_eq!(state.launcher_command().unwrap(), ["editor", "reports"]);
    }

    #[test]
    fn launcher_removed_selection_stays_inactive_across_empty_and_repopulated_catalogs() {
        let mut state = launcher_with(&[("original", false)], "");
        state.set_launcher_entries(Arc::from([]));
        for name in ["new", "another"] {
            let entry = LaunchEntry::new(name.into(), vec![name.into()], false, None, name.into());
            state.set_launcher_entries(Arc::from([entry]));
            assert_eq!(state.overlay_parts().selected, None);
            assert!(state.selected_launch().is_none());
        }
        state.page_selection(-1);
        assert_eq!(state.selected_launch().unwrap().id, "another");
    }

    #[test]
    fn replacing_applications_keeps_window_query_matching() {
        let mut state = launcher_with_windows(
            &[("firefox", false)],
            &[test_window("GitHub", "firefox")],
            "",
        );
        state.push_char('/');
        state.push_char('g');
        assert_eq!(state.selected_window(), Some(42));

        assert!(state.set_launcher_entries(Arc::from(Vec::<LaunchEntry>::new())));
        assert_eq!(state.selected_window(), Some(42));
        assert!(state.overlay_parts().items[0].contains("GitHub"));
    }

    #[test]
    fn what_the_user_actually_launches_comes_first() {
        let now = crate::jwm::features::launcher::now_seconds();
        // Alphabetically "archive" wins; by use, "terminal" does.
        let state = launcher_with(
            &[("archive manager", false), ("terminal", false)],
            &format!("6 {now} terminal\n"),
        );
        assert_eq!(state.overlay_parts().items[0], "terminal");

        // With no history at all the order is alphabetical, as before.
        let state = launcher_with(&[("archive manager", false), ("terminal", false)], "");
        assert_eq!(state.overlay_parts().items[0], "archive manager");
    }

    #[test]
    fn typing_still_outranks_history() {
        // History decides between equally good matches; it must never pull a
        // worse match above a better one, or the launcher stops obeying what
        // was typed.
        let now = crate::jwm::features::launcher::now_seconds();
        let mut state = launcher_with(
            &[("firefox", false), ("files", false)],
            &format!("40 {now} files\n"),
        );
        for ch in "firef".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.overlay_parts().items[0], "firefox");
    }

    fn test_window(title: &str, class: &str) -> crate::jwm::features::launcher::WindowEntry {
        crate::jwm::features::launcher::WindowEntry {
            id: 42,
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
    fn launcher_normalizes_search_keys_only_and_keeps_raw_arguments() {
        let name = "Cafe\u{301}";
        let search = |query: &str| {
            let mut state = launcher_with_windows(
                &[(name, false), ("editor", false)],
                &[test_window(name, "Éditeur")],
                "",
            );
            for ch in query.chars() {
                state.push_char(ch);
            }
            state
        };
        let choice = search("apps:café").selected_launch().unwrap();
        assert_eq!(choice.id, name);
        assert_eq!(choice.command, [name]);
        let window = search("windows:title:café class:e\u{301}diteur");
        assert_eq!(window.selected_window(), Some(42));
        let command = search(&format!("> editor '/tmp/{name} File'"));
        assert_eq!(
            command.launcher_command().unwrap(),
            ["editor", "/tmp/Cafe\u{301} File"]
        );
    }

    #[test]
    fn restore_preview_filters_visible_windows_and_keeps_selection_identity() {
        let mut keys = slotmap::SlotMap::<crate::core::models::ClientKey, ()>::with_key();
        let first = keys.insert(());
        let second = keys.insert(());
        let visible = test_window("visible", "app");
        let mut hidden = test_window("hidden", "app");
        hidden.minimized = true;
        hidden.id = 43;
        let mut another = hidden.clone();
        another.id = 44;
        let mut state = SystemUiState::open_restore_preview(
            vec![visible, hidden, another],
            vec![(43, first), (44, second)],
        );
        assert_eq!(state.overlay_parts().items.len(), 2);
        assert_eq!(state.restore_preview_target(), Some(Some(first)));
        state.move_selection(1);
        assert_eq!(state.restore_preview_target(), Some(Some(second)));
        assert_eq!(state.clone().restore_preview_target(), Some(Some(second)));
        assert!(!state.set_launcher_entries(Arc::from([])));
        assert!(state.selected_launch().is_none());
        state.cancel();
        assert!(!state.is_active());
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn restore_preview_empty_and_typed_commands_remain_window_only() {
        let mut state = SystemUiState::open_restore_preview(Vec::new(), Vec::new());
        assert!(
            state
                .overlay_parts()
                .title
                .ends_with("Restore minimized window")
        );
        assert!(state.overlay_parts().items[0].contains("minimized windows"));
        assert!(state.overlay_parts().selected.is_none());
        assert_eq!(state.restore_preview_target(), Some(None));
        for ch in "1+1".chars() {
            state.push_char(ch);
        }
        assert!(state.computed_result().is_none());
        assert!(state.selected_launch().is_none());
    }

    #[test]
    fn launcher_window_phrases_and_exclusions_never_arm_a_stale_row() {
        let mut first = test_window("Build report", "Editor");
        let mut second = test_window("Build report", "Browser");
        second.id = 75;
        let mut state = launcher_with_windows(&[], &[first.clone(), second], "");
        for ch in r#"/title:"Build report"#.chars() {
            state.push_char(ch);
        }
        assert!(state.overlay_parts().hint.contains("-draft"));
        assert_eq!(state.selected_window(), None);
        assert_eq!(state.select_launcher_shortcut(0), None);
        assert_eq!(state.visible_row_target(0), None);
        for ch in r#"" -draft"#.chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_window(), Some(first.id));
        first.title.push_str(" — Draft");
        assert!(state.update_launcher_window(0, first));
        assert_eq!(state.overlay_parts().items.len(), 1);
        assert_eq!(state.selected_window(), None);
        state.move_selection(1);
        assert_eq!(state.selected_window(), Some(75));
    }

    fn complete_window_filter(state: &mut SystemUiState, last: bool) -> bool {
        let Some(next) = state.launcher_filter_completion(last) else {
            return false;
        };
        let expected = state.search_query().unwrap().to_owned();
        state.complete_launcher_filter(&expected, next)
    }

    #[test]
    fn launcher_filter_completion_is_one_undoable_edit_and_respects_the_caret() {
        use super::query::{QueryMove, QueryRevision};
        use crate::jwm::features::{ClipboardHistory, NotificationCenter};

        let mut minimized = test_window("Notes", "Editor");
        minimized.minimized = true;
        let mut maximized = test_window("Report", "Editor");
        maximized.id = 75;
        maximized
            .flags
            .insert(super::super::window_query::WindowFlags::MAXIMIZED);
        let mut state = launcher_with_windows(&[], &[minimized, maximized], "");
        for ch in "  窗口：-title:draft is:m".chars() {
            state.push_char(ch);
        }
        let original = state.search_query().unwrap().to_owned();
        assert!(state.overlay_parts().hint.contains("Tab complete first"));
        assert!(
            state
                .overlay_parts()
                .hint
                .contains("Shift+Tab complete last")
        );
        assert_eq!(state.selected_window(), None);
        assert!(complete_window_filter(&mut state, false));
        assert_eq!(
            state.search_query(),
            Some("  窗口：-title:draft is:minimized")
        );
        assert_eq!(state.selected_window(), Some(42));
        assert!(!complete_window_filter(&mut state, true));

        let clipboard = ClipboardHistory::new();
        let notices = NotificationCenter::new();
        assert!(state.revise_search_query(QueryRevision::Undo, &clipboard, &notices));
        assert_eq!(state.search_query(), Some(original.as_str()));
        assert_eq!(state.selected_window(), None);
        assert!(complete_window_filter(&mut state, true));
        assert_eq!(state.selected_window(), Some(75));
        assert!(state.revise_search_query(QueryRevision::Undo, &clipboard, &notices));
        assert!(state.move_search_cursor(QueryMove::Character, false, true, false));
        assert!(state.launcher_filter_completion(false).is_none());
        assert!(!complete_window_filter(&mut state, false));
        assert!(state.revise_search_query(QueryRevision::Redo, &clipboard, &notices));
        assert_eq!(state.selected_window(), Some(75));
        assert!(state.revise_search_query(QueryRevision::Undo, &clipboard, &notices));
        state.reset_search_cursor();
        let candidate = state.launcher_filter_completion(false).unwrap();
        state.push_char('x');
        assert!(!state.complete_launcher_filter(&original, candidate));
        assert_eq!(state.search_query(), Some(format!("{original}x").as_str()));
    }

    #[test]
    fn launcher_filter_completion_keeps_overlong_queries_and_their_redo_branch() {
        use super::query::QueryRevision;
        use crate::jwm::features::{ClipboardHistory, NotificationCenter};

        let mut state = launcher_with_windows(&[], &[], "");
        for ch in format!("/{} is:r", "x".repeat(MAX_SHELL_QUERY_CHARS - 6)).chars() {
            state.push_char(ch);
        }
        let original = state.search_query().unwrap().to_owned();
        assert_eq!(original.chars().count(), MAX_SHELL_QUERY_CHARS);
        assert!(!complete_window_filter(&mut state, false));
        assert_eq!(state.search_query(), Some(original.as_str()));
        assert!(!state.overlay_parts().hint.contains("Tab complete first"));
        state.backspace();
        let clipboard = ClipboardHistory::new();
        let notices = NotificationCenter::new();
        assert!(state.revise_search_query(QueryRevision::Undo, &clipboard, &notices));
        assert!(!complete_window_filter(&mut state, false));
        assert!(state.revise_search_query(QueryRevision::Redo, &clipboard, &notices));
        assert_eq!(state.search_query(), Some(&original[..original.len() - 1]));
    }

    #[test]
    fn live_window_filters_hold_identity_when_properties_change() {
        let mut first = test_window("Report 1", "Editor");
        let mut second = test_window("Report 2", "Editor");
        second.id = 75;
        let mut state = launcher_with_windows(&[], &[first.clone(), second.clone()], "");
        for ch in "/title:report class:editor instance:edit".chars() {
            state.push_char(ch);
        }
        state.move_selection(1);
        assert_eq!(state.selected_window(), Some(second.id));
        first.class = "Browser".into();
        assert!(state.update_launcher_window(0, first.clone()));
        assert_eq!(state.selected_window(), Some(second.id));
        assert_eq!(state.overlay_parts().selected, Some(0));
        second.title = "Report 2 — saved".into();
        assert!(state.update_launcher_window(1, second.clone()));
        assert!(state.overlay_parts().items[0].contains("saved"));
        assert!(!state.update_launcher_window(1, first.clone()));
        first.class = "Editor".into();
        assert!(state.update_launcher_window(0, first));
        assert_eq!(state.overlay_parts().selected, Some(1));
        second.instance = "other".into();
        assert!(state.update_launcher_window(1, second.clone()));
        assert_eq!(state.overlay_parts().items.len(), 1);
        assert_eq!(state.selected_window(), None);
        second.instance = "editor".into();
        assert!(state.update_launcher_window(1, second));
        assert_eq!(state.overlay_parts().selected, None);
        state.move_selection(1);
        assert!(state.selected_window().is_some());
    }

    #[test]
    fn launcher_application_filter_keeps_identity_and_disarms_a_removed_match() {
        let mut first = test_window("Editor manual", "Browser");
        let mut second = test_window("Report", "Other");
        second.id = 75;
        second.instance = "Editor".into();
        let mut state = launcher_with_windows(&[], &[first.clone(), second.clone()], "");
        for ch in "/app:editor".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.selected_window(), Some(75));
        assert_eq!(state.overlay_parts().items.len(), 1);
        first.class = "Editor".into();
        assert!(state.update_launcher_window(0, first));
        assert_eq!(state.selected_window(), Some(75));
        second.instance = "Viewer".into();
        assert!(state.update_launcher_window(1, second));
        assert_eq!(state.overlay_parts().items.len(), 1);
        assert_eq!(state.selected_window(), None);
        state.move_selection(1);
        assert_eq!(state.selected_window(), Some(42));
    }

    #[test]
    fn live_window_updates_can_enter_restore_and_mixed_search_without_stealing_selection() {
        let mut keys = slotmap::SlotMap::<crate::core::models::ClientKey, ()>::with_key();
        let key = keys.insert(());
        let mut window = test_window("Notes", "Editor");
        window.minimized = true;
        window.client_key = Some(key);
        let mut restore =
            SystemUiState::open_restore_preview(vec![window.clone()], vec![(window.id, key)]);
        let mut mixed =
            launcher_with_windows(&[("report", false)], std::slice::from_ref(&window), "");
        for ch in "report".chars() {
            restore.push_char(ch);
            mixed.push_char(ch);
        }
        assert_eq!(restore.restore_preview_target(), Some(None));
        assert!(mixed.selected_launch().is_some());
        window.title = "Report".into();
        assert!(restore.update_launcher_window(0, window.clone()));
        assert_eq!(restore.restore_preview_target(), Some(Some(key)));
        assert!(mixed.update_launcher_window(0, window.clone()));
        assert!(mixed.overlay_parts().items[0].contains("Report"));
        assert!(mixed.selected_launch().is_some());
        window.client_key = Some(keys.insert(()));
        window.title = "Reused".into();
        assert!(!restore.update_launcher_window(0, window));
        assert_eq!(restore.restore_preview_target(), Some(Some(key)));
    }

    #[test]
    fn launcher_window_filters_update_click_and_focus_targets_but_restore_keeps_literal_text() {
        let mut first = test_window("class:editor", "Browser");
        let mut second = test_window("项目", "Editor");
        second.id = 91;
        let mut state =
            launcher_with_windows(&[("editor", false)], &[first.clone(), second.clone()], "");
        for ch in "窗口：class:editor 标题：项目".chars() {
            state.push_char(ch);
        }
        let parts = state.overlay_parts();
        assert!(parts.hint.contains("instance:"));
        assert!(parts.items[0].contains("项目"));
        assert_eq!(state.selected_window(), Some(second.id));
        assert_eq!(state.visible_row_target(0), Some(0));
        assert_eq!(state.visible_row_target(1), None);
        assert!(state.launcher_command().is_none());
        state.push_char('x');
        assert_eq!(state.visible_row_target(0), None);
        assert_eq!(state.selected_window(), None);

        let mut keys = slotmap::SlotMap::<crate::core::models::ClientKey, ()>::with_key();
        let expected = keys.insert(());
        first.minimized = true;
        second.minimized = true;
        let mut state = SystemUiState::open_restore_preview(
            vec![first, second],
            vec![(42, expected), (91, keys.insert(()))],
        );
        for ch in "class:editor".chars() {
            state.push_char(ch);
        }
        assert!(!state.launcher_shortcuts_enabled());
        assert_eq!(state.select_launcher_shortcut(0), None);
        assert_eq!(state.restore_preview_target(), Some(Some(expected)));
        assert!(!state.overlay_parts().hint.contains("instance:"));
    }

    #[test]
    fn a_window_row_focuses_and_never_launches() {
        let mut state = launcher_with_windows(
            &[("firefox", false)],
            &[test_window("GitHub", "firefox")],
            "",
        );
        // Nothing typed: applications only, so the documented promise about
        // the first row survives.
        assert!(
            state
                .overlay_parts()
                .items
                .iter()
                .all(|row| !row.contains("GitHub")),
            "windows must stay out of the empty query"
        );

        for ch in "git".chars() {
            state.push_char(ch);
        }
        assert!(state.overlay_parts().items[0].contains("GitHub"));
        // The important half: activating a window row must not spawn a second
        // browser or promote it in the frecency store.
        assert_eq!(state.selected_launch(), None);
        assert_eq!(state.selected_window(), Some(42));
    }

    #[test]
    fn a_slash_lists_windows_only_and_says_so() {
        let mut state = launcher_with_windows(
            &[("firefox", false)],
            &[test_window("GitHub", "firefox")],
            "",
        );
        state.push_char('/');
        let parts = state.overlay_parts();
        assert_eq!(parts.title, "\u{f2d0}  Windows");
        assert_eq!(parts.items.len(), 1);
        assert!(parts.items[0].contains("GitHub"));
        assert_eq!(state.selected_window(), Some(42));

        // A slash query that matches nothing says windows, not applications.
        for ch in "zzz".chars() {
            state.push_char(ch);
        }
        assert!(state.overlay_parts().items[0].contains("No matching windows"));
    }

    #[test]
    fn launcher_base_edits_never_copy_a_stale_literal_or_activate_a_search_row() {
        let mut state = launcher_with_windows(
            &[("base", false)],
            &[test_window("base: 0xff to hex", "test")],
            "",
        );
        for ch in "base: 0xff to hex".chars() {
            state.push_char(ch);
        }
        assert_eq!(state.computed_result(), Some("0xFF"));
        assert_eq!(state.launcher_detail().unwrap().title, "0xFF");
        assert_eq!(state.overlay_parts().items, ["=  0xFF"]);
        assert_eq!(state.select_visible_row(0), Some(false));
        assert!(!state.launcher_shortcuts_enabled());
        state.backspace();
        assert_eq!(state.overlay_parts().selected, None);
        assert_eq!(state.select_visible_row(0), None);
        assert!(state.computed_result().is_none());
        assert!(state.launcher_detail().is_none());
        assert!(state.selected_launch().is_none());
        assert!(state.selected_window().is_none());
        assert!(state.launcher_command().is_none());
        state.push_char('x');
        assert_eq!(state.computed_result(), Some("0xFF"));
    }

    #[test]
    fn launcher_conversions_copy_only_the_number_and_invalid_hints_have_no_target() {
        let mut state =
            launcher_with_windows(&[("=2", false)], &[test_window("=2 h to min", "clock")], "");
        for ch in "=2 h to min".chars() {
            state.push_char(ch);
        }
        let parts = state.overlay_parts();
        assert_eq!(parts.items, ["=  120 min"]);
        assert_eq!(parts.selected, Some(0));
        assert_eq!(state.select_visible_row(0), Some(false));
        assert_eq!(state.visible_row_target(1), None);
        let preview = state.launcher_detail().unwrap();
        assert_eq!(preview.title, "120 min");
        assert!(preview.body.contains("7200 s"));
        assert!(!state.launcher_shortcuts_enabled());
        assert_eq!(state.computed_result(), Some("120"));
        assert!(state.selected_launch().is_none());
        assert!(state.selected_window().is_none());
        assert!(state.launcher_command().is_none());

        state.backspace();
        state.set_launcher_entries(Arc::from([]));
        let parts = state.overlay_parts();
        assert_eq!(parts.selected, None);
        assert!(parts.items[0].contains("compatible units"));
        assert_eq!(state.select_visible_row(0), None);
        assert!(state.launcher_detail().is_none());
        assert!(state.computed_result().is_none());
        assert!(state.launcher_command().is_none());
        assert!(state.selected_window().is_none());
        state.push_char('n');
        assert_eq!(state.computed_result(), Some("120"));
    }

    #[test]
    fn launcher_color_contrast_card_copies_the_ratio_and_rejects_partial_edits() {
        let mut state = launcher_with_windows(&[("contrast:", false)], &[], "");
        for ch in "contrast: #777 on #fff".chars() {
            state.push_char(ch);
        }
        assert!(matches!(
            state.calculator_visual(),
            Some(crate::backend::api::CalculatorVisual::Contrast(_))
        ));
        let detail = state.launcher_detail().unwrap();
        assert_eq!(detail.title, "4.48:1");
        assert!(detail.body.contains("Normal AA   ·   4.5:1   ·   Fail"));
        assert_eq!(state.computed_result(), Some("4.48:1"));
        assert!(state.overlay_parts().items[0].contains("AA large only"));
        assert_eq!(state.select_visible_row(0), Some(false));
        assert!(!state.launcher_shortcuts_enabled());
        state.backspace();
        assert_eq!(state.overlay_parts().title, "Color contrast");
        assert!(state.calculator_visual().is_none());
        assert!(state.computed_result().is_none());
        assert!(state.launcher_detail().is_none());
        assert!(state.selected_launch().is_none());
        assert!(state.launcher_command().is_none());
        assert_eq!(state.select_visible_row(0), None);
    }

    #[test]
    fn launcher_contrast_suggestion_keeps_the_swatch_and_hex_copy_in_sync() {
        let mut state = launcher_with_windows(&[("contrast:", false)], &[], "");
        for ch in "contrast: #777 #fff to AA".chars() {
            state.push_char(ch);
        }
        let overlay = state.overlay_parts();
        assert!(overlay.items[0].contains("#767676"));
        assert!(overlay.items[0].contains("4.54:1"));
        assert!(overlay.hint.contains("copy HEX"));
        assert_eq!(state.computed_result(), Some("#767676"));
        let detail = state.launcher_detail().unwrap();
        assert_eq!(detail.title, "#767676");
        assert_eq!(detail.caption, "4.48:1 → 4.54:1");
        assert_eq!(state.select_visible_row(0), Some(false));
        state.push_char('A');
        assert_eq!(state.computed_result(), Some("#595959"));
        state.push_char('A');
        assert_eq!(state.computed_result(), None);
        assert!(state.calculator_visual().is_none());
        assert!(state.launcher_detail().is_none());
        assert_eq!(state.select_visible_row(0), None);
    }

    #[test]
    fn launcher_clock_is_one_copy_target_and_invalid_edits_leave_none() {
        let mut state = launcher_with_windows(
            &[("time:", false)],
            &[test_window(
                "time: 2026-07-14 17:30 San Francisco to Tokyo",
                "clock",
            )],
            "",
        );
        for ch in "time: 2026-07-14 17:30 San Francisco to Tokyo".chars() {
            state.push_char(ch);
        }
        let preview = state.launcher_detail().unwrap();
        assert_eq!(preview.title, "2026-07-15 09:30 +09:00");
        assert!(preview.body.contains("Next day"));
        let answer = state.calculator_visual().unwrap();
        assert!(
            matches!(&answer, crate::backend::api::CalculatorVisual::Clock(clock) if clock.city == "Tokyo")
        );
        state.set_launcher_entries(Arc::from([]));
        assert_eq!(state.calculator_visual(), Some(answer));
        assert_eq!(state.computed_result(), Some(preview.title.as_str()));
        assert_eq!(state.select_visible_row(0), Some(false));
        assert!(!state.launcher_shortcuts_enabled());
        assert!(state.selected_launch().is_none());
        assert!(state.selected_window().is_none());
        assert!(state.launcher_command().is_none());
        state.backspace();
        assert_eq!(state.overlay_parts().title, "World clock");
        assert!(state.calculator_visual().is_none());
        assert!(state.launcher_detail().is_none());
        assert!(state.computed_result().is_none());
        assert_eq!(state.select_visible_row(0), None);
    }

    #[test]
    fn launcher_meeting_copies_a_single_snapshot_and_cancels_incomplete_edits() {
        let mut state = launcher_with(&[], "");
        for ch in "time: 2026-01-03 9:00 UTC to Tokyo, Paris".chars() {
            state.push_char(ch);
        }
        let parts = state.overlay_parts();
        assert_eq!(parts.title, "Meeting planner");
        assert_eq!(parts.items.len(), 1);
        assert_eq!(parts.selected, Some(0));
        let answer = state.calculator_visual().unwrap();
        assert!(
            matches!(&answer, crate::backend::api::CalculatorVisual::Meeting(rows) if rows.len() == 3)
        );
        state.set_launcher_entries(Arc::from([]));
        assert_eq!(state.calculator_visual(), Some(answer));
        let plan = "UTC 2026-01-03 09:00 +00:00\nTokyo 2026-01-03 18:00 +09:00\nParis 2026-01-03 10:00 +01:00";
        assert_eq!(state.computed_result(), Some(plan));
        assert_eq!(state.select_visible_row(0), Some(false));
        assert_eq!(state.select_visible_row(1), None);
        assert!(!state.launcher_shortcuts_enabled());
        state.push_char(',');
        assert!(state.computed_result().is_none());
        assert!(state.calculator_visual().is_none());
        assert_eq!(state.select_visible_row(0), None);
        state.backspace();
        assert_eq!(state.computed_result(), Some(plan));
    }

    #[test]
    fn launcher_dates_only_activate_the_value_on_the_selected_row() {
        let mut state = launcher_with_windows(
            &[("date:", false)],
            &[test_window("date: 2024-02-28 + 1d", "clock")],
            "",
        );
        for ch in "date: 2024-02-28 + 1d".chars() {
            state.push_char(ch);
        }
        let preview = state.launcher_detail().unwrap();
        assert_eq!(preview.title, "2024-02-29");
        assert!(preview.body.contains("Thursday"));
        assert_eq!(state.overlay_parts().items, ["=  2024-02-29  ·  Thu"]);
        assert_eq!(state.computed_result(), Some("2024-02-29"));
        assert_eq!(state.select_visible_row(0), Some(false));
        assert!(!state.launcher_shortcuts_enabled());
        assert!(state.selected_launch().is_none());
        assert!(state.selected_window().is_none());
        assert!(state.launcher_command().is_none());

        state.backspace();
        state.set_launcher_entries(Arc::from([]));
        assert!(state.overlay_parts().selected.is_none());
        assert!(state.select_visible_row(0).is_none());
        assert!(state.computed_result().is_none());
        assert!(state.launcher_detail().is_none());
        assert!(state.launcher_command().is_none());

        let mut state = launcher_with(&[], "");
        for ch in "日期：2026-10-01到2026-09-01".chars() {
            state.push_char(ch);
        }
        let preview = state.launcher_detail().unwrap();
        assert_eq!(preview.title, "-30 days");
        assert!(preview.body.contains("4 weeks, 2 days earlier"));
        assert_eq!(state.computed_result(), Some("-30"));
    }

    #[test]
    fn launcher_conversion_display_and_copy_share_the_same_precision() {
        for (query, number, unit) in [
            ("149 B to TB", "1.49e-10", "TB"),
            ("1 B to GiB", "9.3132257461548e-10", "GiB"),
            ("1000 mi to in", "63360000", "in"),
        ] {
            let mut state = launcher_with(&[], "");
            for ch in query.chars() {
                state.push_char(ch);
            }
            assert_eq!(
                state.launcher_detail().unwrap().title,
                format!("{number} {unit}")
            );
            assert_eq!(state.computed_result(), Some(number), "{query}");
            assert_eq!(state.overlay_parts().items, [format!("=  {number} {unit}")]);
        }
    }

    #[test]
    fn an_arithmetic_query_answers_instead_of_searching() {
        let mut state = launcher_with(&[("firefox", false)], "");
        for ch in "1920*0.6".chars() {
            state.push_char(ch);
        }
        let parts = state.overlay_parts();
        assert_eq!(parts.title, "\u{f1ec}  Calculator");
        assert_eq!(parts.items, ["=  1152"]);
        assert!(parts.hint.contains("copy"));
        assert_eq!(state.computed_result(), Some("1152"));
        // Enter must not launch anything while an answer is showing.
        assert_eq!(state.selected_launch(), None);

        // Backspacing past the operator returns to the application list.
        for _ in 0..4 {
            state.backspace();
        }
        assert_eq!(state.computed_result(), None);
        assert_eq!(state.overlay_parts().title, "\u{f135}  Applications");
    }

    #[test]
    fn a_terminal_application_is_marked_in_the_list() {
        let state = launcher_with(&[("htop", true), ("firefox", false)], "");
        let items = state.overlay_parts().items;
        assert!(
            items
                .iter()
                .any(|row| row.starts_with("htop") && row.contains('\u{f120}'))
        );
        assert!(items.iter().any(|row| row == "firefox"));
        let choice = state.selected_launch().expect("a row");
        assert_eq!(choice.id, "firefox", "alphabetical without history");
        assert!(!choice.terminal);
    }

    #[test]
    fn locked_overlay_parts_mask_the_password() {
        let mut state = SystemUiState::lock();
        for ch in "hunter2".chars() {
            state.push_char(ch);
        }
        let parts = state.overlay_parts();
        assert!(state.is_locked());
        assert!(parts.items.iter().any(|line| line.contains(&"*".repeat(7))));
        assert!(!parts.items.iter().any(|line| line.contains("hunter2")));
    }

    #[test]
    fn clearing_the_lock_password_keeps_the_lock_and_removes_feedback() {
        let mut state = SystemUiState::Locked {
            scope: LockScope::Session,
            password: "hunter2".into(),
            message: "Authentication failed".into(),
            clock: "15:42".into(),
            date: "Monday, 27 July 2026".into(),
            caps_lock: false,
            now_playing: None,
            auth: AuthAttempt::Idle,
        };

        assert!(state.clear_lock_password());
        assert!(state.is_locked());
        let parts = state.overlay_parts();
        assert!(parts.items.iter().any(|line| line.contains("Password  ")));
        assert!(!parts.items.iter().any(|line| line.contains('*')));
        assert!(!parts.items.iter().any(|line| line.contains("failed")));
        assert!(!SystemUiState::Inactive.clear_lock_password());
    }

    /// A fixed wall-clock moment for the lock-screen rows: 15:42 on Monday,
    /// 27 July 2026 — the same instant the calendar card's tests pin.
    fn lock_test_time() -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 7, 27)
            .and_then(|date| date.and_hms_opt(15, 42, 0))
            .expect("valid test time")
    }

    #[test]
    fn the_calendar_hint_advertises_clicking_the_edge_days() {
        let state = SystemUiState::calendar(lock_test_time());
        let parts = state.overlay_parts();
        // The pointer's month/year flips sit next to the keyboard's, in the
        // same "gesture  action" grammar the hint line always used.
        assert!(
            parts.hint.contains("click edge days  month"),
            "{}",
            parts.hint
        );
        assert!(
            parts.hint.contains("click weekday sides  year"),
            "{}",
            parts.hint
        );
        assert!(parts.hint.contains("click clock  today"), "{}", parts.hint);
        assert!(parts.hint.contains("\u{f060}/\u{f061}  month"));
        assert!(parts.hint.contains("t  today"));
        assert!(parts.hint.contains("Esc  close"));
    }

    #[test]
    fn the_calendar_view_is_exposed_only_while_the_card_is_up() {
        let state = SystemUiState::calendar(lock_test_time());
        let view = state.calendar_view().expect("the calendar has a view");
        assert_eq!((view.year, view.month), (2026, 7));
        assert!(SystemUiState::Inactive.calendar_view().is_none());
        assert!(SystemUiState::lock().calendar_view().is_none());
    }

    #[test]
    fn the_lock_overlay_leads_with_the_clock_and_date() {
        let state = SystemUiState::locked_at(lock_test_time());
        let parts = state.overlay_parts();
        assert_eq!(parts.items[0], "\u{f017}  15:42");
        // The date row spells out exactly what the calendar card's clock line
        // spells out for the same moment.
        assert_eq!(parts.items[1], "Monday, 27 July 2026");
        let calendar_line = crate::jwm::features::calendar::clock_line(&lock_test_time());
        assert!(calendar_line.starts_with(parts.items[1].as_str()));
        // Status and password rows keep their places underneath, and the caps
        // row stays hidden until the modifier is actually on.
        assert_eq!(parts.items[2], "Enter password to unlock");
        assert!(parts.items[3].contains("Password"));
        assert_eq!(parts.items.len(), 4);
    }

    #[test]
    fn the_lock_clock_repaints_only_when_the_rendered_minute_changes() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        let same_minute = lock_test_time() + chrono::Duration::seconds(45);
        assert!(!state.refresh_lock_clock(same_minute));
        let next_minute = lock_test_time() + chrono::Duration::minutes(1);
        assert!(state.refresh_lock_clock(next_minute));
        assert_eq!(state.overlay_parts().items[0], "\u{f017}  15:43");
        // A midnight crossing updates the date row together with the clock.
        let before_midnight = chrono::NaiveDate::from_ymd_opt(2026, 7, 27)
            .and_then(|date| date.and_hms_opt(23, 59, 10))
            .expect("valid test time");
        assert!(state.refresh_lock_clock(before_midnight));
        assert!(state.refresh_lock_clock(before_midnight + chrono::Duration::minutes(1)));
        let parts = state.overlay_parts();
        assert_eq!(parts.items[0], "\u{f017}  00:00");
        assert_eq!(parts.items[1], "Tuesday, 28 July 2026");
        // Outside the lock there is nothing to refresh.
        assert!(!SystemUiState::Inactive.refresh_lock_clock(lock_test_time()));
    }

    #[test]
    fn the_caps_lock_row_appears_with_the_modifier_and_coexists_with_errors() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        state.authentication_failed();
        // Only a real change reports one.
        assert!(!state.set_lock_caps_lock(false));
        assert!(state.set_lock_caps_lock(true));
        assert!(!state.set_lock_caps_lock(true));
        let parts = state.overlay_parts();
        assert_eq!(parts.items[0], "\u{f017}  15:42");
        assert_eq!(parts.items[2], "Authentication failed");
        assert_eq!(parts.items[4], "\u{f11c}  Caps Lock is on");
        assert!(state.set_lock_caps_lock(false));
        let parts = state.overlay_parts();
        assert!(!parts.items.iter().any(|line| line.contains("Caps Lock")));
        // The clock and the error row survived both toggles, and non-lock
        // states ignore the setter entirely.
        assert_eq!(parts.items[0], "\u{f017}  15:42");
        assert_eq!(parts.items[2], "Authentication failed");
        assert!(!SystemUiState::Inactive.set_lock_caps_lock(true));
    }

    /// A media state the lock-row tests share: playing, with both halves of
    /// the position fraction the bridge polls.
    fn now_playing_state() -> crate::jwm::features::MediaState {
        crate::jwm::features::MediaState {
            player: "spotify".into(),
            identity: "Spotify".into(),
            status: crate::jwm::features::PlaybackStatus::Playing,
            title: "Blue in Green".into(),
            artist: "Miles Davis".into(),
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
            position_us: Some(161_000_000),
            length_us: Some(245_000_000),
            players: Vec::new(),
            player_details: Vec::new(),
            art_path: None,
        }
    }

    #[test]
    fn the_now_playing_row_trails_the_lock_rows_while_a_player_is_active() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        assert!(state.set_lock_now_playing(Some(&now_playing_state())));
        let parts = state.overlay_parts();
        // Every interactive row keeps its pinned place…
        assert_eq!(parts.items[0], "\u{f017}  15:42");
        assert_eq!(parts.items[1], "Monday, 27 July 2026");
        assert_eq!(parts.items[2], "Enter password to unlock");
        assert_eq!(parts.items[3], "\u{f084}  Password  ");
        // …and the media row comes last, in the control center's grammar
        // minus the transport cluster: title, artist, the polled position.
        assert_eq!(parts.items.len(), 5);
        assert_eq!(
            parts.items[4],
            "\u{f001}  Blue in Green \u{2014} Miles Davis  2:41 / 4:05   \u{f04b}"
        );
        // A render-time snapshot draws the row too.
        assert_eq!(state.clone().overlay_parts().items, parts.items);
        // The caps row still glues itself to the password row, ahead of the
        // media row.
        assert!(state.set_lock_caps_lock(true));
        let parts = state.overlay_parts();
        assert_eq!(parts.items.len(), 6);
        assert_eq!(parts.items[4], "\u{f11c}  Caps Lock is on");
        assert_eq!(
            parts.items[5],
            "\u{f001}  Blue in Green \u{2014} Miles Davis  2:41 / 4:05   \u{f04b}"
        );
    }

    #[test]
    fn the_now_playing_row_mirrors_the_paused_shape_and_holds_its_position() {
        let mut paused = now_playing_state();
        paused.status = crate::jwm::features::PlaybackStatus::Paused;
        let mut state = SystemUiState::locked_at(lock_test_time());
        assert!(state.set_lock_now_playing(Some(&paused)));
        let parts = state.overlay_parts();
        // Paused shows exactly what the control center shows for paused: the
        // same row with the pause icon, the position holding its last poll.
        assert_eq!(
            parts.items[4],
            "\u{f001}  Blue in Green \u{2014} Miles Davis  2:41 / 4:05   \u{f04c}"
        );
        let control = crate::jwm::features::media::control_row(&paused);
        let prefix = parts.items[4]
            .strip_suffix('\u{f04c}')
            .expect("the status icon trails the lock row");
        assert!(
            control.starts_with(prefix),
            "the control row extends the lock row's text with its transport cluster: {control}"
        );
    }

    #[test]
    fn the_now_playing_row_repaints_only_when_what_it_shows_changes() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        // No player: no row, and an absent push reports no change — a
        // player-less lock screen stays byte-identical to before.
        assert!(!state.set_lock_now_playing(None));
        assert_eq!(state.overlay_parts().items.len(), 4);

        let playing = now_playing_state();
        assert!(state.set_lock_now_playing(Some(&playing)));
        // The sweep re-pushing an unchanged state formats to the same row.
        assert!(!state.set_lock_now_playing(Some(&playing)));
        // Pausing changes the icon once; the frozen position then holds the
        // row across every later sweep.
        let mut paused = playing.clone();
        paused.status = crate::jwm::features::PlaybackStatus::Paused;
        assert!(state.set_lock_now_playing(Some(&paused)));
        assert!(!state.set_lock_now_playing(Some(&paused)));
        // A playing track's position advances every sweep, and the label
        // changes with it: an honest repaint each time.
        let mut later = playing.clone();
        later.position_us = Some(164_000_000);
        assert!(state.set_lock_now_playing(Some(&later)));
        // Churn the row cannot show — the transport capabilities — is free.
        let mut capabilities = later.clone();
        capabilities.can_go_next = false;
        assert!(!state.set_lock_now_playing(Some(&capabilities)));
        // The player going away drops the row once; then nothing changes.
        assert!(state.set_lock_now_playing(None));
        assert_eq!(state.overlay_parts().items.len(), 4);
        assert!(!state.set_lock_now_playing(None));
        // Outside the lock the setter is inert.
        assert!(!SystemUiState::Inactive.set_lock_now_playing(Some(&playing)));
    }

    #[test]
    fn the_now_playing_row_leaves_the_password_and_status_rows_untouched() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        for ch in "pw".chars() {
            state.push_char(ch);
        }
        assert!(state.set_lock_now_playing(Some(&now_playing_state())));
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Enter password to unlock");
        assert_eq!(parts.items[3], "\u{f084}  Password  **");
        assert!(parts.items[4].starts_with('\u{f001}'));
        // A failed attempt wipes the field and keeps the error row, exactly
        // as without a player; the media row rides through both.
        state.authentication_failed();
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Authentication failed");
        assert_eq!(parts.items[3], "\u{f084}  Password  ");
        assert!(parts.items[4].starts_with('\u{f001}'));
        // Typing the next attempt clears the error, not the media row; and
        // "Verifying…" takes the same status row with it undisturbed.
        state.push_char('x');
        state.authentication_started();
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Verifying\u{2026}");
        assert_eq!(parts.items[3], "\u{f084}  Password  *");
        assert!(parts.items[4].starts_with('\u{f001}'));
    }

    fn poll_until_settled(state: &mut SystemUiState) -> AuthPoll {
        for _ in 0..200 {
            let outcome = state.poll_authentication();
            if outcome != AuthPoll::Pending {
                return outcome;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        AuthPoll::Pending
    }

    #[test]
    fn the_lock_screen_runs_one_authentication_at_a_time() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        // Nothing exists outside the lock screen.
        assert_eq!(
            SystemUiState::Inactive.poll_authentication(),
            AuthPoll::Pending
        );
        assert_eq!(SystemUiState::Inactive.begin_authentication(), None);
        assert_eq!(state.poll_authentication(), AuthPoll::Pending);

        // Enter takes the field and announces the wait on the status row.
        for ch in "hunter2".chars() {
            state.push_char(ch);
        }
        let (release, wait) = std::sync::mpsc::channel();
        let password = state.begin_authentication().expect("the field to submit");
        assert_eq!(password, "hunter2");
        state.track_authentication(BackgroundJob::spawn(move || {
            wait.recv().unwrap();
            true
        }));
        assert_eq!(state.overlay_parts().items[2], "Verifying\u{2026}");

        // Enter is dead while the worker holds a password — the field keeps
        // collecting the next attempt instead, and typing clears the
        // progress row exactly like it clears an error.
        assert_eq!(state.begin_authentication(), None);
        state.push_char('x');
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Enter password to unlock");
        assert_eq!(parts.items[3], "\u{f084}  Password  *");
        assert_eq!(state.poll_authentication(), AuthPoll::Pending);

        // Esc keeps its clear-the-field behavior and does not cancel or
        // otherwise touch the in-flight worker.
        assert!(state.clear_lock_password());
        assert_eq!(state.poll_authentication(), AuthPoll::Pending);

        release.send(()).unwrap();
        assert_eq!(poll_until_settled(&mut state), AuthPoll::Completed(true));
        // The slot retired: a second Enter submits again, and an idle poll
        // stays quiet.
        assert_eq!(state.poll_authentication(), AuthPoll::Pending);
        for ch in "again".chars() {
            state.push_char(ch);
        }
        assert!(state.begin_authentication().is_some());
    }

    #[test]
    fn a_failed_authentication_retires_the_slot_and_keeps_the_error_row() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        state.push_char('x');
        assert!(state.begin_authentication().is_some());
        state.track_authentication(BackgroundJob::spawn(|| false));
        assert_eq!(poll_until_settled(&mut state), AuthPoll::Completed(false));
        // The tick's failure path: today's row, today's wiped field.
        state.authentication_failed();
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Authentication failed");
        assert_eq!(parts.items[3], "\u{f084}  Password  ");
        assert_eq!(state.poll_authentication(), AuthPoll::Pending);
    }

    #[test]
    fn an_aborted_authentication_clears_only_the_progress_row() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        state.authentication_started();
        assert_eq!(state.overlay_parts().items[2], "Verifying\u{2026}");
        // The user kept typing the next attempt after Enter; a refused
        // worker clears the lie but not their typing.
        state.push_char('y');
        state.authentication_started();
        state.authentication_aborted();
        let parts = state.overlay_parts();
        assert_eq!(parts.items[2], "Enter password to unlock");
        assert_eq!(parts.items[3], "\u{f084}  Password  *");
        // Non-lock states ignore all three setters.
        let mut inactive = SystemUiState::Inactive;
        inactive.authentication_started();
        inactive.authentication_aborted();
        inactive.authentication_failed();
        assert!(!inactive.is_locked());
    }

    #[test]
    fn a_cloned_lock_never_inherits_an_in_flight_authentication() {
        let mut state = SystemUiState::locked_at(lock_test_time());
        let (release, wait) = std::sync::mpsc::channel();
        assert!(state.begin_authentication().is_some());
        state.track_authentication(BackgroundJob::spawn(move || {
            wait.recv().unwrap();
            true
        }));
        let mut cloned = state.clone();
        // The clone is a render-time snapshot: no worker, no pending answer.
        assert_eq!(cloned.poll_authentication(), AuthPoll::Pending);
        assert!(cloned.begin_authentication().is_some());
        release.send(()).unwrap();
        assert_eq!(poll_until_settled(&mut state), AuthPoll::Completed(true));
    }

    #[test]
    fn info_search_filters_shortcut_and_description() {
        let mut state = SystemUiState::info(
            "KEYS",
            vec![
                "Mod1+j  focus next".into(),
                "Mod1+Return  terminal".into(),
                "Mod1+b  toggle bar".into(),
            ],
        );
        for ch in "term".chars() {
            state.push_char(ch);
        }
        let text = state.overlay_text();
        assert!(text.contains("Mod1+Return  terminal"));
        assert!(!text.contains("focus next"));
        state.backspace();
        assert!(state.overlay_text().contains("ter_"));
    }

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> MonitorLayoutEntry {
        MonitorLayoutEntry {
            name: name.into(),
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn monitor_cycles_handle_integer_extremes_without_overflow() {
        assert_eq!(cycle_index(usize::MAX - 1, usize::MAX, 2), 1);
        assert_eq!(cycle_index(usize::MAX - 1, usize::MAX, -1), usize::MAX - 2);
        assert_eq!(cycle_index(usize::MAX, 3, isize::MIN), 1);
        assert_eq!(cycle_index(2, 3, isize::MAX), 0);
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("one", 0, 0, 100, 100),
            monitor("two", 100, 0, 100, 100),
            monitor("three", 200, 0, 100, 100),
        ]);
        state.cycle_monitor(isize::MIN);
        let SystemUiState::MonitorLayout {
            selected,
            reference,
            ..
        } = state
        else {
            panic!("expected monitor layout");
        };
        assert_eq!(selected, 1);
        assert_eq!(reference, 0);
    }

    #[test]
    fn monitor_layout_normalizes_extreme_coordinates_without_wrapping() {
        let state = SystemUiState::monitor_layout(vec![
            monitor("left", i32::MIN, i32::MIN, 100, 100),
            monitor("right", i32::MAX, i32::MAX, 100, 100),
        ]);
        assert_eq!(
            state.monitor_layout_entries().unwrap(),
            [
                monitor("left", 0, 0, 100, 100),
                monitor("right", i32::MAX, i32::MAX, 100, 100),
            ]
        );
        assert!(!state.overlay_text().is_empty());
        for direction in [
            MonitorDirection::Left,
            MonitorDirection::Right,
            MonitorDirection::Above,
            MonitorDirection::Below,
        ] {
            let mut state = SystemUiState::monitor_layout(vec![
                monitor("target", i32::MIN, i32::MIN, 200, 200),
                monitor("anchor", i32::MAX, i32::MAX, 100, 100),
                monitor("origin", i32::MIN, i32::MIN, 100, 100),
            ]);
            state.place_monitor(direction);
            state.align_monitor_start();
            state.align_monitor_center();
            state.align_monitor_end();
            state.fine_tune_monitor(MonitorDirection::Below, i32::MAX);
            assert!(
                state
                    .monitor_layout_entries()
                    .unwrap()
                    .iter()
                    .any(|output| (output.x, output.y) == (0, 0))
            );
            assert!(!state.overlay_text().is_empty());
        }
        assert_eq!(
            aligned_position(i32::MAX, 100, 200, MonitorAlignment::End),
            i32::MAX - 100
        );
        assert_eq!(
            aligned_position(i32::MAX, 100, 200, MonitorAlignment::Center),
            i32::MAX - 50
        );
    }

    #[test]
    fn monitor_layout_places_target_relative_to_reference() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 2560, 1440),
        ]);

        state.place_monitor(MonitorDirection::Left);

        assert_eq!(
            state.monitor_layout_entries().unwrap(),
            [
                monitor("eDP-1", 0, 0, 1920, 1080),
                monitor("HDMI-1", 1920, 0, 2560, 1440),
            ]
        );
    }

    #[test]
    fn monitor_reference_steps_count_only_other_outputs() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("one", 0, 0, 100, 100),
            monitor("two", 100, 0, 100, 100),
            monitor("three", 200, 0, 100, 100),
            monitor("four", 300, 0, 100, 100),
        ]);
        state.cycle_monitor_reference(3);
        let SystemUiState::MonitorLayout { reference, .. } = &state else {
            panic!()
        };
        assert_eq!(*reference, 1);
        state.cycle_monitor_reference(-2);
        let SystemUiState::MonitorLayout {
            selected,
            reference,
            ..
        } = &state
        else {
            panic!()
        };
        assert_eq!(*selected, 0);
        assert_eq!(*reference, 2);
    }

    #[test]
    fn monitor_layout_cycles_target_without_using_it_as_reference() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("one", 0, 0, 100, 100),
            monitor("two", 100, 0, 100, 100),
            monitor("three", 200, 0, 100, 100),
        ]);

        state.cycle_monitor(1);
        state.place_monitor(MonitorDirection::Below);

        let text = state.overlay_text();
        assert!(text.contains(" * one  100x100  @ 0,0"));
        assert!(text.contains(">  two  100x100  @ 0,100"));
    }

    #[test]
    fn monitor_layout_keeps_horizontal_attachment_while_adjusting_vertical_offset() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 2560, 1440),
        ]);

        state.place_monitor(MonitorDirection::Right);
        state.fine_tune_monitor(MonitorDirection::Below, 10);
        state.fine_tune_monitor(MonitorDirection::Below, 1);

        assert_eq!(
            state.monitor_layout_entries().unwrap(),
            [
                monitor("eDP-1", 2560, 11, 1920, 1080),
                monitor("HDMI-1", 0, 0, 2560, 1440),
            ]
        );
        assert!(state.overlay_text().contains("vertical offset +11 px"));
    }

    #[test]
    fn monitor_layout_centers_different_height_outputs_on_cross_axis() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 2560, 1440),
        ]);

        state.place_monitor(MonitorDirection::Right);
        state.align_monitor_center();

        assert_eq!(
            state.monitor_layout_entries().unwrap(),
            [
                monitor("eDP-1", 2560, 180, 1920, 1080),
                monitor("HDMI-1", 0, 0, 2560, 1440),
            ]
        );
    }

    #[test]
    fn monitor_layout_rejects_adjustment_that_breaks_locked_axis() {
        let mut state = SystemUiState::monitor_layout(vec![
            monitor("one", 0, 0, 100, 100),
            monitor("two", 100, 0, 100, 100),
        ]);

        state.place_monitor(MonitorDirection::Left);
        let before = state.monitor_layout_entries().unwrap().to_vec();
        state.fine_tune_monitor(MonitorDirection::Left, 10);

        assert_eq!(state.monitor_layout_entries().unwrap(), before);
        assert!(state.overlay_text().contains("fine-tune with Up/Down"));
    }

    #[test]
    fn monitor_layout_preview_marks_target_and_reference() {
        let state = SystemUiState::monitor_layout(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 1920, 0, 2560, 1440),
        ]);
        let text = state.overlay_text();

        assert!(text.contains("DISPLAY LAYOUT"));
        assert!(text.contains(">  eDP-1"));
        assert!(text.contains(" * HDMI-1"));
        assert!(text.contains("apply layout"));
    }

    fn audio_device(id: &str, description: &str, is_default: bool) -> AudioDevice {
        AudioDevice {
            id: id.to_string(),
            description: description.to_string(),
            is_default,
        }
    }

    #[test]
    fn audio_picker_opens_on_the_device_in_use() {
        let devices = [
            audio_device("49", "HDMI", false),
            audio_device("52", "Speakers", true),
        ];
        let state = SystemUiState::audio_picker(AudioDirection::Output, &devices);
        assert_eq!(state.audio_picker_direction(), Some(AudioDirection::Output));
        assert_eq!(state.selected_audio_device().as_deref(), Some("52"));
        // The other picker must not answer for this one.
        assert!(!state.is_list(ListKind::AudioInput));
    }

    /// After a switch the rows are replaced, and the marker has to follow the
    /// device that actually became default rather than the one asked for.
    #[test]
    fn refilled_audio_rows_move_the_marker() {
        let mut state = SystemUiState::audio_picker(
            AudioDirection::Input,
            &[
                audio_device("1", "Built-in Mic", true),
                audio_device("2", "Headset Mic", false),
            ],
        );
        state.move_selection(1);
        assert_eq!(state.selected_audio_device().as_deref(), Some("2"));
        state.set_audio_devices(
            AudioDirection::Input,
            &[
                audio_device("1", "Built-in Mic", false),
                audio_device("2", "Headset Mic", true),
            ],
        );
        let parts = state.overlay_parts();
        assert!(parts.items[1].starts_with('\u{f192}'));
        assert!(parts.items[0].starts_with('\u{f10c}'));
        assert_eq!(state.selected_audio_device().as_deref(), Some("2"));
    }

    #[test]
    fn media_players_picker_opens_on_the_active_player() {
        let state = crate::jwm::features::MediaState {
            player: "mpv".into(),
            identity: "mpv".into(),
            status: crate::jwm::features::PlaybackStatus::Playing,
            title: "Track".into(),
            artist: "Artist".into(),
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
            position_us: None,
            length_us: None,
            players: vec!["spotify".into(), "mpv".into(), "firefox".into()],
            art_path: None,
            player_details: vec![
                crate::jwm::features::PlayerDetail {
                    player: "spotify".into(),
                    identity: "Spotify".into(),
                    status: crate::jwm::features::PlaybackStatus::Paused,
                },
                crate::jwm::features::PlayerDetail {
                    player: "mpv".into(),
                    identity: "mpv".into(),
                    status: crate::jwm::features::PlaybackStatus::Playing,
                },
                crate::jwm::features::PlayerDetail {
                    player: "firefox".into(),
                    identity: "Mozilla Firefox".into(),
                    status: crate::jwm::features::PlaybackStatus::Stopped,
                },
            ],
        };
        let panel = SystemUiState::media_players_picker(&state);
        assert!(panel.is_media_players_picker());
        assert_eq!(panel.selected_media_player(), Some("mpv"));
        let parts = panel.overlay_parts();
        assert!(
            parts.items[1].starts_with('\u{f192}'),
            "active row is marked"
        );
        assert!(parts.items[0].starts_with('\u{f10c}'));
        assert!(parts.items[2].starts_with('\u{f10c}'));
        // Keys stay bus suffixes; labels prefer Identity + status cue.
        assert!(
            parts.items[0].contains("Spotify") && parts.items[0].ends_with('\u{f04c}'),
            "{}",
            parts.items[0]
        );
        assert!(
            parts.items[1].contains("mpv") && parts.items[1].ends_with('\u{f04b}'),
            "{}",
            parts.items[1]
        );
        assert!(
            parts.items[2].contains("Mozilla Firefox") && parts.items[2].ends_with('\u{f04d}'),
            "{}",
            parts.items[2]
        );

        // Fewer than two players: the Media-row `o` arm must not open this
        // picker. The constructor itself still builds an empty/single list
        // for the refresh path; the gate lives on the key.
        const SOURCE: &str = include_str!("../input_handler.rs");
        let arm = SOURCE
            .split_once("ControlKind::Media =>")
            .expect("the Media control arm")
            .1
            .split_once("ControlKind::Volume =>")
            .expect("the arm that follows it")
            .0;
        assert!(
            arm.contains("KEY_o") && arm.contains("players.len() >= 2"),
            "o must refuse to open with fewer than two players"
        );
        assert!(
            arm.contains("media_players_picker"),
            "o no longer opens the Players picker"
        );
    }

    #[test]
    fn media_players_picker_falls_back_to_suffix_without_details() {
        let state = crate::jwm::features::MediaState {
            player: "mpv".into(),
            identity: "mpv".into(),
            status: crate::jwm::features::PlaybackStatus::Playing,
            title: "Track".into(),
            artist: "Artist".into(),
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
            position_us: None,
            length_us: None,
            players: vec!["spotify".into(), "mpv".into()],
            player_details: Vec::new(),
            art_path: None,
        };
        let panel = SystemUiState::media_players_picker(&state);
        let parts = panel.overlay_parts();
        assert_eq!(
            parts.items[0],
            format!("{}  spotify", '\u{f10c}'),
            "old-bridge push keeps suffix-only rows"
        );
        assert_eq!(parts.items[1], format!("{}  mpv", '\u{f192}'));
        assert_eq!(panel.selected_media_player(), Some("mpv"));
    }

    #[test]
    fn quick_settings_switches_section_rules_and_theme_swatches_populate_cleanly() {
        let hub = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            night_light: true,
            do_not_disturb: false,
            idle_inhibited: true,
            ..Default::default()
        });
        assert!(hub.uses_output_scale());
        let parts = hub.overlay_parts();
        let switches = hub.toggle_switches(&parts.items, "DejaVu Sans 11", 15.0);
        let slots: Vec<(u8, bool)> = switches.iter().map(|s| (s.slot, s.on)).collect();
        assert!(
            slots.contains(&(0, true)),
            "Night Light switch missing: {slots:?}"
        );
        assert!(slots.contains(&(1, false)), "DND switch missing: {slots:?}");
        assert!(
            slots.contains(&(2, true)),
            "Caffeine switch missing: {slots:?}"
        );
        assert!(
            switches
                .iter()
                .all(|s| s.span[0] > 0.0 && s.span[1] >= 12.0)
        );

        let rules = hub.section_rules(&parts.items, "DejaVu Sans 11", 15.0);
        assert!(!rules.is_empty(), "Shell Hub should expose section rules");

        let picker = SystemUiState::theme_picker("aurora");
        assert!(picker.uses_output_scale());
        let theme_parts = picker.overlay_parts();
        let swatches = picker.theme_swatches(
            &theme_parts.items,
            "aurora",
            [0.08, 0.43, 0.94, 1.0],
            "DejaVu Sans 11",
            15.0,
        );
        assert_eq!(swatches.len(), crate::config::KNOWN_UI_THEMES.len());
        assert_eq!(swatches.iter().filter(|s| s.is_current).count(), 1);

        let locked = SystemUiState::lock();
        assert!(!locked.uses_output_scale());
    }

    #[test]
    fn clipboard_color_swatches_render_for_hex_and_rgb_entries_only() {
        let mut history = crate::jwm::features::ClipboardHistory::new();
        history.record("plain note", 1_000);
        history.record("rgb(255, 107, 107)", 2_000);
        history.record("#3b82f6", 3_000);
        let picker = SystemUiState::clipboard_picker(&history);
        let parts = picker.overlay_parts();
        let swatches =
            picker.clipboard_color_swatches(&history, &parts.items, "DejaVu Sans 11", 15.0);
        assert_eq!(swatches.len(), 2);
        assert_eq!(swatches[0].row, 0);
        assert!((swatches[0].surface[2] - 246.0 / 255.0).abs() < 1e-5);
        assert_eq!(swatches[1].row, 1);
        assert_eq!(swatches[1].surface[0], 1.0);
    }

    #[test]
    fn clipboard_detail_follows_deep_search_hits_without_changing_the_copy() {
        let text = format!("{}\n  target 项目\n  next line", "先前的文字\n".repeat(256));
        let history = clipboard_history(&[&text]);
        let mut picker = SystemUiState::clipboard_picker(&history);
        for ch in "项目".chars() {
            picker.push_clipboard_query(ch, &history);
        }
        assert_eq!(
            picker.clipboard_detail(&history).unwrap().body,
            "…  target 项目\n  next line"
        );
        picker.clear_clipboard_query(&history);
        assert!(
            picker
                .clipboard_detail(&history)
                .unwrap()
                .body
                .starts_with("先前的文字")
        );
        assert_eq!(picker.selected_clipboard(), Some(0));
    }

    #[test]
    fn clipboard_detail_tracks_identity_and_hides_for_confirmation() {
        use crate::jwm::features::{ClipboardHistory, clipboard::ClipboardClearScope};
        let mut history = ClipboardHistory::new();
        history.record("older copy", 1);
        history.record("#3b82f6", 2);
        let mut picker = SystemUiState::clipboard_picker(&history);
        assert_eq!(picker.clipboard_detail(&history).unwrap().category, "Color");
        history.record("new arrival", 3);
        assert_eq!(picker.clipboard_detail(&history).unwrap().category, "Color");
        history.remove(1);
        assert!(picker.clipboard_detail(&history).is_none());
        picker.refresh_clipboard(&history);
        assert!(picker.clipboard_detail(&history).is_none());
        picker.move_selection(1);
        assert!(picker.clipboard_detail(&history).is_some());
        picker.request_clipboard_clear(&history, ClipboardClearScope::All);
        assert!(picker.clipboard_detail(&history).is_none());
        assert!(
            SystemUiState::clipboard_picker(&ClipboardHistory::new())
                .clipboard_detail(&history)
                .is_none()
        );
    }
}
