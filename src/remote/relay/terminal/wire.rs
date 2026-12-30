// Synced from jterm_core/adapters/terminal_remote by scripts/sync-terminal-remote.py.
//! JTerm phone protocol v1. The five adapters and the broker use this same
//! closed request grammar. Never add a process launcher or a raw byte tunnel.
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
pub const MAX_TEXT: usize = 128 * 1024;
pub const MAX_RUNS: usize = 4096;
pub const CARD_BYTES: usize = 32 * 1024;
pub const CARD_RUNS: usize = 768;
pub const SOCKET_DIR: &str = "jterm-remote-v1";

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

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    Read {
        pane: String,
        #[serde(default)]
        known: String,
    },
    Write {
        pane: String,
        generation: u32,
        input: Input,
    },
}

impl Request {
    pub fn valid(&self) -> bool {
        let id = match self {
            Self::List => return true,
            Self::Read { pane, known } if known.len() <= 32 => pane,
            Self::Write { pane, input, .. } if input.valid() => pane,
            _ => return false,
        };
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    Text { text: String, submit: bool },
    Key { key: Key },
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
}

impl Frame {
    // Limit both layout work and allocations on a phone, including input
    // from a separately operated host. Wire byte limits are enforced too.
    pub fn valid(&self) -> bool {
        if !(1..=MAX_COLS).contains(&self.cols)
            || !(1..=MAX_ROWS).contains(&self.rows.len())
            || self.history >= self.rows.len()
            || self.history > HISTORY
            || self.revision.len() != 16
            || !self.revision.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
        let color = |value| matches!(value, -1..=255 | 0x1000000..=0x1ffffff);
        let mut bytes = 0;
        // A decoration-limited row can still have plain text either side of the cursor.
        for (index, Run(text, fg, bg, flags)) in self.rows.iter().flatten().enumerate() {
            bytes += text.len();
            if index >= MAX_RUNS + 3 * MAX_ROWS + CARD_RUNS
                || bytes > MAX_TEXT + CARD_BYTES
                || *flags > 63
                || !color(*fg)
                || !color(*bg)
                || text.chars().any(unsafe_character)
            {
                return false;
            }
        }
        true
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Catalog { panes: Vec<Pane> },
    Frame { frame: Frame },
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
