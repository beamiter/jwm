// Synced from jterm_core/adapters/terminal_remote by scripts/sync-terminal-remote.py.
//! JTerm phone protocol v1. The five adapters and the broker use this same
//! closed request grammar. No command, executable path, argv or raw byte tunnel.
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const MAX_REQUEST: usize = 16 * 1024;
// Keep text and every encoding of Enter in a single 4096-byte PTY
// admission. Never split the last character or submit separately.
pub const MAX_INPUT_TEXT: usize = 4000;
pub const MAX_REPLY: usize = 512 * 1024;
pub const MAX_PANES: usize = 128;
pub const MAX_ROWS: usize = 160;
pub const MAX_COLS: usize = 512;
pub const HISTORY: usize = 48;
/// Live snapshots keep the original small tail. Additional scrollback is a
/// separate, read-only exchange, bounded independently of the retained log.
pub const PAGE_ROWS: usize = 96;
pub const MAX_TEXT: usize = 128 * 1024;
pub const MAX_RUNS: usize = 4096;
pub const CARD_BYTES: usize = 32 * 1024;
pub const CARD_RUNS: usize = 768;
pub const SOCKET_DIR: &str = "jterm-remote-v1";

// Old v1 peers reject an empty pane with Invalid, without closing the channel
// or looking up any terminal. A positive response replaces the initial List.
const PAGED_CATALOG: &str = "jterm-history-v1";
// As with paging, the probe itself uses the original v1 grammar. A broker
// must negotiate on every hop before sending any of the new fields.
const CODEX_CATALOG: &str = "jterm-codex-v1";

// Workspace probes can return native creation capabilities.
// Never send new commands or catalog fields to an unnegotiated v1 peer.
const OPEN_CATALOG: &str = "jterm-open-v1";
const CHORD_CATALOG: &str = "jterm-chords-v1";

pub fn valid_pane(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn valid_cursor(cursor: &str) -> bool {
    (1..=64).contains(&cursor.len())
        && cursor
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum App {
    Anvil,
    Forge,
    Ember,
    Frost,
    Aether,
}

impl App {
    pub fn name(self) -> &'static str {
        match self {
            Self::Anvil => "anvil",
            Self::Forge => "forge",
            Self::Ember => "ember",
            Self::Frost => "frost",
            Self::Aether => "aether",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pane {
    pub id: String,
    pub app: App,
    pub pid: u32,
    pub number: u32,
    pub label: String,
    pub writable: bool,
}

/// A closed set of local profiles. Only the computer resolves a program and
/// a working directory. Opening cannot carry terminal input or a shell line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Start {
    Shell,
    Block,
    Unified,
    Chat,
    Codex,
    Agy,
}

#[allow(dead_code)] // Some frontends only need the closed enum.
impl Start {
    pub fn name(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Block => "block",
            Self::Unified => "unified",
            Self::Chat => "chat",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub fn integrated(self) -> bool {
        matches!(self, Self::Block | Self::Unified | Self::Chat)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenTarget {
    Window { app: App },
    Tab { pane: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    Open {
        target: OpenTarget,
        start: Start,
    },
    Read {
        pane: String,
        #[serde(default)]
        known: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pages: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        codex: bool,
    },
    History {
        pane: String,
        generation: u32,
        cursor: String,
    },
    Write {
        pane: String,
        generation: u32,
        input: Input,
    },
}

impl Request {
    #[allow(dead_code)] // Only brokers initiate capability negotiation.
    pub fn paged_catalog() -> Self {
        Self::Read {
            pane: String::new(),
            known: PAGED_CATALOG.into(),
            pages: false,
            codex: false,
        }
    }

    #[allow(dead_code)]
    pub fn codex_catalog() -> Self {
        Self::Read {
            pane: String::new(),
            known: CODEX_CATALOG.into(),
            pages: false,
            codex: false,
        }
    }

    #[allow(dead_code)]
    pub fn open_catalog() -> Self {
        Self::Read {
            pane: String::new(),
            known: OPEN_CATALOG.into(),
            pages: false,
            codex: false,
        }
    }

    #[allow(dead_code)]
    pub fn chord_catalog() -> Self {
        Self::Read {
            pane: String::new(),
            known: CHORD_CATALOG.into(),
            pages: false,
            codex: false,
        }
    }

    pub fn wants_chords(&self) -> bool {
        matches!(self, Self::Read { pane, known, pages: false, codex: false }
            if pane.is_empty() && known == CHORD_CATALOG)
    }

    pub fn wants_workspace(&self) -> bool {
        matches!(self, Self::Read { pane, known, pages: false, codex: false }
            if pane.is_empty() && matches!(known.as_str(), OPEN_CATALOG | CHORD_CATALOG))
    }

    pub fn is_catalog(&self) -> bool {
        matches!(self, Self::List)
            || self.wants_workspace()
            || matches!(self, Self::Read { pane, known, pages: false, codex: false }
                if pane.is_empty() && matches!(known.as_str(), PAGED_CATALOG | CODEX_CATALOG))
    }

    pub fn valid(&self) -> bool {
        if self.is_catalog() {
            return true;
        }
        let id = match self {
            Self::Open {
                target: OpenTarget::Window { .. },
                ..
            } => return true,
            Self::Open {
                target: OpenTarget::Tab { pane },
                ..
            } => pane,
            Self::Read { pane, known, .. } if known.len() <= 32 => pane,
            Self::History {
                pane,
                generation,
                cursor,
            } if *generation != 0 && valid_cursor(cursor) => pane,
            Self::Write { pane, input, .. } if input.valid() => pane,
            _ => return false,
        };
        valid_pane(id)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    Text {
        text: String,
        submit: bool,
    },
    Key {
        key: Key,
    },
    /// One physical key with its modifiers. No modifier-down state or
    /// user-provided escape sequence ever travels to the terminal.
    Chord {
        key: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        ctrl: bool,
    },
    Codex {
        action: CodexAction,
    },
}

/// The phone keyboard has a fixed US layout. Resolve Shift locally and
/// preserve the unshifted key for keyboard protocols that distinguish it.
pub fn chord_name(key: &str, shift: bool) -> Option<&'static str> {
    const BASE: &str = "abcdefghijklmnopqrstuvwxyz`1234567890-=[]\\;',./";
    const SHIFT: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ~!@#$%^&*()_+{}|:\"<>?";
    Some(match key {
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        "page_up" => "PageUp",
        "page_down" => "PageDown",
        "insert" => "Insert",
        "delete" => "Delete",
        "tab" => "Tab",
        "enter" => "Enter",
        "escape" => "Escape",
        "backspace" => "Backspace",
        "space" => " ",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        _ if key.len() == 1 => {
            let i = BASE.find(key)?;
            let layout = if shift { SHIFT } else { BASE };
            &layout[i..i + 1]
        }
        _ => return None,
    })
}

// No generic pointer, escape payload or free-form modifier. The terminal owner
// reconstructs a disclosure hit from its current foreground screen.
#[derive(Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodexAction {
    Toggle { row: usize, id: String },
    Scroll { lines: i8 },
    Transcript,
    Inspect,
    Find,
    Warnings,
    Latest,
    Slash,
    Mention,
    Paste { text: String, submit: bool },
}

#[derive(Clone, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disclosure {
    pub row: usize,
    pub id: String,
}

#[derive(Clone, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexView {
    pub mouse: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub latest: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toggles: Vec<Disclosure>,
}

fn valid_disclosure(row: usize, id: &str) -> bool {
    row < MAX_ROWS && id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

impl CodexView {
    pub fn permits(&self, action: &CodexAction) -> bool {
        match action {
            CodexAction::Toggle { row, id } => {
                self.mouse && self.toggles.iter().any(|t| t.row == *row && t.id == *id)
            }
            CodexAction::Scroll { .. } => self.mouse,
            CodexAction::Latest => self.latest,
            CodexAction::Paste { .. } | CodexAction::Slash | CodexAction::Mention => self.prompt,
            _ => true,
        }
    }

    fn valid(&self, f: &Frame) -> bool {
        (!self.mouse || (f.alternate && !f.clipped))
            && (!self.latest || (self.mouse && !self.prompt))
            && (!self.prompt || !f.clipped)
            && (self.mouse || self.toggles.is_empty())
            && self.toggles.len() <= f.rows.len()
            && self
                .toggles
                .windows(2)
                .all(|pair| pair[0].row < pair[1].row)
            && self
                .toggles
                .iter()
                .all(|d| d.row < f.rows.len() && valid_disclosure(d.row, &d.id))
    }
}

pub fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
        | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

impl Input {
    pub fn valid(&self) -> bool {
        match self {
            Self::Key { .. } => true,
            Self::Chord { key, shift, .. } => chord_name(key, *shift).is_some(),
            Self::Codex { action } => match action {
                CodexAction::Toggle { row, id } => valid_disclosure(*row, id),
                CodexAction::Scroll { lines } => matches!(*lines, -16..=-1 | 1..=16),
                // Newlines and indentation are literal only inside a single
                // owner-generated bracketed paste to a foreground Codex.
                CodexAction::Paste { text, .. } => {
                    !text.is_empty()
                        && text.len() <= MAX_INPUT_TEXT
                        && text
                            .chars()
                            .all(|c| matches!(c, '\n' | '\t') || !unsafe_character(c))
                }
                _ => true,
            },
            Self::Text { text, .. } => {
                !text.is_empty()
                    && text.len() <= MAX_INPUT_TEXT
                    && !text.chars().any(unsafe_character)
            }
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Enter,
    Backspace,
    Tab,
    BackTab,
    Escape,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlK,
    CtrlL,
    CtrlR,
    CtrlU,
    CtrlW,
    CtrlZ,
}

// Text, foreground, background, decoration bits. -1 denotes the default,
// 0..255 an ANSI index and 0x1000000 | RGB a direct colour. Never HTML.
#[derive(Clone, Hash, Serialize, Deserialize)]
pub struct Run(pub String, pub i32, pub i32, pub u8);

#[derive(Clone, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub rows: Vec<Vec<Run>>,
    pub cols: usize,
    pub history: usize,
    pub alternate: bool,
    pub generation: u32,
    pub writable: bool,
    pub revision: String,
    pub clipped: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub history_cursor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<Box<CodexView>>,
}

/// A page has neither a cursor glyph nor input authority. Its continuation
/// names the next older physical rows, independently of the live revision.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryPage {
    pub rows: Vec<Vec<Run>>,
    pub cols: usize,
    pub cursor: String,
    pub clipped: bool,
}

fn valid_rows(rows: &[Vec<Run>], allow_cursor: bool) -> bool {
    let color = |value| matches!(value, -1..=255 | 0x1000000..=0x1ffffff);
    let mut bytes = 0;
    // A decoration-limited row can still have plain text either side of the cursor.
    for (index, Run(text, fg, bg, flags)) in rows.iter().flatten().enumerate() {
        bytes += text.len();
        if index >= MAX_RUNS + 3 * MAX_ROWS + CARD_RUNS
            || bytes > MAX_TEXT + CARD_BYTES
            || *flags > 63
            || (!allow_cursor && flags & 16 != 0)
            || !color(*fg)
            || !color(*bg)
            || text.chars().any(unsafe_character)
        {
            return false;
        }
    }
    true
}

impl HistoryPage {
    pub fn valid(&self) -> bool {
        (1..=MAX_COLS).contains(&self.cols)
            && (1..=PAGE_ROWS).contains(&self.rows.len())
            && (self.cursor.is_empty() || valid_cursor(&self.cursor))
            && valid_rows(&self.rows, false)
    }
}

impl Frame {
    // Limit both layout work and allocations on a phone, including input
    // from a separately operated host. Wire byte limits are enforced too.
    pub fn valid(&self) -> bool {
        if !(1..=MAX_COLS).contains(&self.cols)
            || !(1..=MAX_ROWS).contains(&self.rows.len())
            || self.history >= self.rows.len()
            || self.history > HISTORY
            || (self.alternate && self.history != 0)
            || self.revision.len() != 16
            || !self.revision.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
        (self.history_cursor.is_empty() || (!self.alternate && valid_cursor(&self.history_cursor)))
            && self.codex.as_ref().is_none_or(|view| view.valid(self))
            && valid_rows(&self.rows, true)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Catalog {
        panes: Vec<Pane>,
    },
    Workspace {
        panes: Vec<Pane>,
        windows: Vec<App>,
        tabs: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        chords: Vec<String>,
    },
    /// A native tab reports its exact, fresh PTY identity.
    Opened {
        pane: String,
    },
    /// A new window joins the catalog asynchronously. Only its first pane
    /// in this exact process can match the receipt.
    Started {
        app: App,
        pid: u32,
    },
    Unavailable,
    Frame {
        frame: Frame,
    },
    History(HistoryPage),
    Expired,
    Unchanged,
    Accepted,
    ReadOnly,
    Gone,
    Busy,
    Invalid,
    Unconfirmed,
}

// A short read, an invalid object or an oversized length retires the stream.
// Use the same stream for the whole exchange. Never retry writes.
pub fn receive<T: DeserializeOwned>(stream: &mut impl Read, max: usize) -> io::Result<T> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if !(1..=max).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn send(stream: &mut impl Write, value: &impl Serialize, max: usize) -> io::Result<()> {
    let data = serde_json::to_vec(value)?;
    if data.len() > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)?;
    stream.flush()
}

/// Verify the actual connected peer as well as the private socket directory.
pub fn peer(stream: &std::os::unix::net::UnixStream) -> io::Result<(u32, u32)> {
    use std::os::fd::AsRawFd;
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: Linux fills exactly one ucred on success. Both output buffers
    // are live until the call returns, and the descriptor is borrowed.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // SAFETY: the successful call above initialized a complete ucred.
    let cred = unsafe { cred.assume_init() };
    Ok((
        cred.uid,
        cred.pid
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidData)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_are_one_physical_key_and_only_boolean_modifiers() {
        let valid =
            |json: &str| serde_json::from_str::<Input>(json).is_ok_and(|input| input.valid());
        assert!(valid(r#"{"kind":"chord","key":"left","shift":true}"#));
        assert!(valid(
            r#"{"kind":"chord","key":"f12","ctrl":true,"alt":true}"#
        ));
        assert!(!valid(r#"{"kind":"chord","key":"@"}"#));
        for key in [
            "",
            " ",
            "A",
            "shift",
            "ctrl_c",
            "a\n",
            "\u{1b}[D",
            "é",
            "f13",
            "left+right",
        ] {
            let json = serde_json::json!({"kind": "chord", "key": key});
            assert!(!valid(&json.to_string()));
        }
        assert!(!valid(r#"{"kind":"chord","key":"x","ctrl":1}"#));
        assert!(!valid(r#"{"kind":"chord","key":"x","raw":"abc"}"#));
        assert_eq!(chord_name("2", true), Some("@"));
        assert_eq!(chord_name("'", true), Some("\""));
        assert_eq!(chord_name("/", true), Some("?"));
        let probe = Request::chord_catalog();
        assert!(
            probe.valid() && probe.is_catalog() && probe.wants_workspace() && probe.wants_chords()
        );
        assert!(!Request::open_catalog().wants_chords());
    }

    #[test]
    fn native_open_is_negotiated_and_has_no_free_form_arguments() {
        let request = Request::open_catalog();
        for kind in [
            Start::Shell,
            Start::Block,
            Start::Unified,
            Start::Chat,
            Start::Codex,
            Start::Agy,
        ] {
            let encoded = serde_json::to_string(&kind).unwrap();
            assert_eq!(encoded.trim_matches('"'), kind.name());
            assert_eq!(serde_json::from_str::<Start>(&encoded).unwrap(), kind);
        }
        assert!(request.valid() && request.is_catalog() && request.wants_workspace());
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"op":"read","pane":"","known":"jterm-open-v1"}"#
        );
        assert!(!Request::codex_catalog().wants_workspace());
        let valid = |text| serde_json::from_str::<Request>(text).is_ok_and(|v| v.valid());
        assert!(valid(
            r#"{"op":"open","target":{"kind":"window","app":"ember"},"start":"shell"}"#
        ));
        assert!(valid(
            r#"{"op":"open","target":{"kind":"tab","pane":"0123456789abcdef0123456789abcdef"},"start":"codex"}"#
        ));
        for text in [
            r#"{"op":"open","target":{"kind":"window","app":"other"},"start":"shell"}"#,
            r#"{"op":"open","target":{"kind":"window","app":"ember","path":"."},"start":"shell"}"#,
            r#"{"op":"open","target":{"kind":"window","app":"forge"},"start":"command"}"#,
            r#"{"op":"open","target":{"kind":"tab","pane":"short"},"start":"codex"}"#,
            r#"{"op":"open","target":{"kind":"tab","pid":123},"start":"shell"}"#,
            r#"{"op":"open","target":{"kind":"window","app":"ember"},"start":"shell","args":[]}"#,
        ] {
            assert!(!valid(text), "{text}");
        }
    }

    #[test]
    fn codex_actions_are_bounded_and_do_not_relax_legacy_text() {
        let probe = Request::codex_catalog();
        assert!(probe.valid() && probe.is_catalog());
        assert_eq!(
            serde_json::to_string(&probe).unwrap(),
            r#"{"op":"read","pane":"","known":"jterm-codex-v1"}"#
        );
        let action = |action| Input::Codex { action };
        for lines in [-128, -17, 0, 17, 127] {
            assert!(!action(CodexAction::Scroll { lines }).valid());
        }
        for lines in [-16, -1, 1, 16] {
            assert!(action(CodexAction::Scroll { lines }).valid());
        }
        let toggle = |row, id: &str| action(CodexAction::Toggle { row, id: id.into() }).valid();
        assert!(toggle(0, "abcd0123abcd0123"));
        assert!(!toggle(MAX_ROWS, "abcd0123abcd0123"));
        assert!(!toggle(0, "arbitrary"));
        let paste = |text: &str| {
            action(CodexAction::Paste {
                text: text.into(),
                submit: false,
            })
            .valid()
        };
        assert!(paste("说明\n\tlet a = 1;"));
        for text in ["", "\r", "\u{1b}[201~", "\u{2067}x", "\u{0085}", "\u{0000}"] {
            assert!(!paste(text));
        }
        assert!(!paste(&"中".repeat(1334)));
        let single_line = Input::Text {
            text: "a\nb".into(),
            submit: true,
        };
        assert!(!single_line.valid());
        assert!(serde_json::from_str::<Input>(
            r#"{"kind":"codex","action":{"name":"toggle","row":1,"id":"0000000011111111","column":3}}"#
        ).is_err());
    }

    #[test]
    fn paging_never_changes_a_legacy_request_or_unadvertised_frame() {
        let legacy = format!(
            r#"{{"op":"read","pane":"{}","known":"abc"}}"#,
            "a".repeat(32)
        );
        let request: Request = serde_json::from_str(&legacy).unwrap();
        assert!(request.valid());
        assert!(!request.is_catalog());
        assert_eq!(serde_json::to_string(&request).unwrap(), legacy);
        let probe = Request::paged_catalog();
        assert!(probe.valid() && probe.is_catalog());
        assert_eq!(
            serde_json::to_string(&probe).unwrap(),
            r#"{"op":"read","pane":"","known":"jterm-history-v1"}"#
        );
        for known in ["", "jterm-history", "jterm-history-v2"] {
            let other = Request::Read {
                pane: String::new(),
                known: known.into(),
                pages: false,
                codex: false,
            };
            assert!(!other.valid());
        }
        let encoded = r#"{"rows":[[]],"cols":20,"history":0,"alternate":false,"generation":1,"writable":false,"revision":"aaaaaaaaaaaaaaaa","clipped":false}"#;
        let mut frame: Frame = serde_json::from_str(encoded).unwrap();
        assert!(frame.valid());
        assert_eq!(serde_json::to_string(&frame).unwrap(), encoded);
        frame.history_cursor = "h1234567890abcdef0".into();
        assert!(frame.valid());
        frame.alternate = true;
        assert!(!frame.valid());
        frame.history_cursor.clear();
        frame.rows.push(vec![]);
        frame.history = 1;
        assert!(!frame.valid());
    }

    #[test]
    fn bounded_history_is_read_only_and_cannot_carry_cursor_paint() {
        for cursor in ["", "a\n", "宽", "a/b", &"1".repeat(65)] {
            let request = Request::History {
                pane: "a".repeat(32),
                generation: 1,
                cursor: cursor.into(),
            };
            assert!(!request.valid());
        }
        let page = HistoryPage {
            rows: vec![vec![Run("e\u{301}宽".into(), 5, -1, 0)]],
            cols: 40,
            cursor: String::new(),
            clipped: false,
        };
        assert!(page.valid());
        let mut data = serde_json::to_value(Reply::History(page)).unwrap();
        assert_eq!(data["status"], "history");
        assert_eq!(data["cursor"], "");
        assert!(data.get("frame").is_none());
        let Reply::History(mut page) = serde_json::from_value(data.clone()).unwrap() else {
            panic!()
        };
        data["writable"] = true.into();
        assert!(serde_json::from_value::<Reply>(data).is_err());
        page.rows[0][0].3 = 16;
        assert!(!page.valid());
        page.rows[0][0].3 = 0;
        page.rows[0][0].0 = "\x1b[31m".into();
        assert!(!page.valid());
        page.rows.clear();
        assert!(!page.valid());
        page.rows.resize(PAGE_ROWS, Vec::new());
        assert!(page.valid());
        page.rows.push(Vec::new());
        assert!(!page.valid());
    }

    #[test]
    fn text_cannot_smuggle_a_key_or_change_visual_order() {
        for text in [
            "",
            "one\ntwo",
            "abc\r",
            "x\t",
            "\x1b[0m",
            "\u{9b}",
            "\u{202e}",
            &"a".repeat(MAX_INPUT_TEXT + 1),
        ] {
            let event = Input::Text {
                text: text.into(),
                submit: false,
            };
            assert!(!event.valid());
        }
        let event = Input::Text {
            text: "你好 👋".into(),
            submit: true,
        };
        assert!(event.valid());
        for submit in [false, true] {
            let text = format!("{}字", "a".repeat(MAX_INPUT_TEXT - 3));
            let input = |text| Input::Text { text, submit };
            assert!(input(text.clone()).valid());
            assert!(!input(text + "x").valid());
        }
        for body in [
            r#"{"kind":"key","key":"raw"}"#,
            r#"{"kind":"key","key":"enter","text":"x"}"#,
            r#"{"kind":"text","text":"x"}"#,
        ] {
            assert!(serde_json::from_str::<Input>(body).is_err());
        }
    }
    #[test]
    fn framing_owns_one_bounded_message_at_a_time() {
        let mut bytes = vec![];
        send(&mut bytes, &Request::List, MAX_REQUEST).unwrap();
        let size = bytes.len();
        send(&mut bytes, &Reply::Gone, MAX_REPLY).unwrap();
        let mut input = bytes.as_slice();
        assert!(matches!(
            receive(&mut input, MAX_REQUEST),
            Ok(Request::List)
        ));
        assert_eq!(input.len(), bytes.len() - size);
        assert!(matches!(receive(&mut input, MAX_REPLY), Ok(Reply::Gone)));
        assert!(receive::<Request>(&mut [255u8; 4].as_slice(), MAX_REQUEST).is_err());
        assert!(receive::<Request>(&mut &bytes[..size - 1], MAX_REQUEST).is_err());
    }
}
