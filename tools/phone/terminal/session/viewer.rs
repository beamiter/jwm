//! A shared tab stays a PTY of the owner, with its own geometry. Each guest
//! has an independent viewport, proposal selection and unpublished draft.
mod chords;
mod chrome;
pub(super) mod menu;
mod mirror;
mod proposals;
mod reconnect;
mod replay;
mod review;
mod search;
use super::cli::Endpoint;
use super::{Client, RemoteResult, Request, Response, Role, State, ui, wire};
use review::Review;
use signal_hook::{consts::signal, flag};
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use wire::{Input, Key, Run};

const WAITING: &str = "等待源窗格 · 输入已暂停";
const STALLED: Duration = Duration::from_secs(1);

struct Tty {
    original: libc::termios,
    mouse: bool,
}

impl Tty {
    fn enter() -> RemoteResult<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("join needs an interactive terminal".into());
        }
        // SAFETY: fd 0 stays open and both structures live through tcsetattr.
        let guard = unsafe {
            let mut original = std::mem::zeroed();
            if libc::tcgetattr(0, &mut original) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSAFLUSH, &raw) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Self {
                original,
                mouse: false,
            }
        };
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[2J")?;
        out.flush()?;
        Ok(guard)
    }

    fn read(&self, bytes: &mut Vec<u8>, timeout: i32) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd describes the one borrowed descriptor.
        match unsafe { libc::poll(&mut fd, 1, timeout) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => return Ok(()),
            _ => {}
        }
        let mut buffer = [0; 4096];
        // Read exactly what poll observed. Buffered read-ahead could otherwise
        // survive tcflush across a reconnect or hide the tail of a paste.
        // SAFETY: fd 0 is our tty and buffer is writable for its full length.
        let count = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend(&buffer[..count as usize]);
        Ok(())
    }

    fn discard_input(&self) -> io::Result<()> {
        // SAFETY: fd 0 is the borrowed terminal used by enter() and read().
        if unsafe { libc::tcflush(0, libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        if self.mouse {
            let _ = out.write_all(b"\x1b[?1000l\x1b[?1006l");
        }
        let _ = out.write_all(b"\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        // SAFETY: restore the settings captured on entry.
        unsafe {
            libc::tcsetattr(0, libc::TCSAFLUSH, &self.original);
        }
    }
}

enum Event {
    Text(String),
    Key(Key),
    Chord(Input),
    Control(char),
    Pointer(menu::Pointer),
    Invalid,
}

// Parse terminal key sequences locally. In particular, never interpret
// carriage returns, shortcuts or terminal escapes inside a paste as commands.
#[derive(Default)]
struct Keyboard {
    bytes: Vec<u8>,
    oversized: bool,
    mouse: bool,
}

impl Keyboard {
    fn next(&mut self) -> Option<Event> {
        const PASTE: &[u8] = b"\x1b[200~";
        const END: &[u8] = b"\x1b[201~";
        let b = &self.bytes;
        let byte = *b.first()?;
        let (count, event) = if b.starts_with(PASTE) {
            let Some(end) = b.windows(END.len()).position(|s| s == END) else {
                if b.len() > wire::MAX_INPUT_TEXT + PASTE.len() + END.len() {
                    self.oversized = true;
                    self.bytes.drain(PASTE.len()..b.len() - END.len());
                }
                return None;
            };
            let text = std::str::from_utf8(&b[PASTE.len()..end]);
            let event = match (std::mem::take(&mut self.oversized), text) {
                (false, Ok(t)) => Event::Text(t.replace("\r\n", "\n").replace('\r', "\n")),
                _ => Event::Invalid,
            };
            (end + END.len(), event)
        } else if b.starts_with(b"\x1b[") || b.starts_with(b"\x1bO") {
            let end = b[2..].iter().position(|v| (0x40..=0x7e).contains(v));
            let count = match end {
                Some(i) => i + 3,
                None if b.len() < 32 => return None,
                None => b.len(),
            };
            let event = match &b[2..count] {
                b"A" => Event::Key(Key::Up),
                b"B" => Event::Key(Key::Down),
                b"C" => Event::Key(Key::Right),
                b"D" => Event::Key(Key::Left),
                b"H" | b"1~" => Event::Key(Key::Home),
                b"F" | b"4~" => Event::Key(Key::End),
                b"3~" => Event::Key(Key::Delete),
                b"5~" => Event::Key(Key::PageUp),
                b"6~" => Event::Key(Key::PageDown),
                b"Z" => Event::Key(Key::BackTab),
                packet if self.mouse => {
                    menu::Pointer::parse(packet).map_or(Event::Invalid, Event::Pointer)
                }
                packet => chords::sequence(b[1] == b'O', packet),
            };
            (count, event)
        } else if byte == 27 && b.get(1).is_some_and(u8::is_ascii_alphabetic) {
            (2, chords::alt_letter(b[1]))
        } else if byte < 32 || byte == 127 {
            let event = match byte {
                13 => Event::Key(Key::Enter),
                8 | 127 => Event::Key(Key::Backspace),
                9 => Event::Key(Key::Tab),
                27 if b.len() == 1 => return None,
                27 => Event::Key(Key::Escape),
                _ => Event::Control((byte + 96) as char),
            };
            (1, event)
        } else {
            let end = b
                .iter()
                .position(|v| *v < 32 || *v == 127)
                .unwrap_or(b.len());
            match std::str::from_utf8(&b[..end]) {
                Ok(s) => (end, Event::Text(s.into())),
                Err(e) if e.valid_up_to() != 0 => {
                    let s = std::str::from_utf8(&b[..e.valid_up_to()]).unwrap();
                    (s.len(), Event::Text(s.into()))
                }
                Err(e) if e.error_len().is_none() && end == b.len() => return None,
                Err(_) => (end, Event::Invalid),
            }
        };
        self.bytes.drain(..count);
        Some(event)
    }
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Mode {
    #[default]
    Proposal,
    Text,
    Submit,
    Key,
    Check,
}

#[derive(Default, PartialEq, Eq)]
enum Screen {
    #[default]
    Board,
    Mirror,
    MirrorBoard,
}

#[derive(Default)]
struct View {
    screen: Screen,
    mode: Mode,
    draft: String,
    notice: String,
    selected: Option<u64>,
    details: bool,
    detail_top: usize,
    review: Option<Review>,
    replay: replay::Replay,
    left: usize,
    quit: bool,
    paused: bool,
    info: Option<usize>,
    search: Option<search::Search>,
    panel: Option<proposals::Panel>,
    protected: bool,
}

impl View {
    fn disarm(&mut self) {
        if self.mode != Mode::Check {
            self.mode = Mode::Proposal;
            self.notice.clear();
        }
    }

    fn overlay(&self) -> bool {
        self.info.is_some()
            || self.search.is_some()
            || self.panel.is_some()
            || self.frozen()
            || self.replay.active()
    }

    fn close_overlays(&mut self) {
        self.info = None;
        self.search = None;
        self.panel = None;
        self.review = None;
        self.replay.close();
        self.left = 0;
    }

    // Local inspection can only return to an unarmed board. Publishing or
    // sending text needs a separate input read after the transition.
    fn show_board(&mut self, selected: Option<u64>, details: bool) {
        if self.screen == Screen::Mirror {
            self.toggle_mirror();
        }
        self.close_overlays();
        self.mode = Mode::Proposal;
        self.selected = selected;
        self.details = details;
        self.detail_top = 0;
        if !self.paused {
            self.notice.clear();
        }
    }

    fn panel_key(&mut self, state: &State, event: Event, size: (usize, usize)) {
        let Some(panel) = &mut self.panel else { return };
        match event {
            Event::Control('q' | '}') => self.quit = true,
            Event::Control('p' | 'c') | Event::Key(Key::Escape) => self.panel = None,
            Event::Key(Key::Enter) | Event::Control('y') => {
                let Some(id) = panel.selected(state) else {
                    return;
                };
                let copy = matches!(event, Event::Control('y'));
                if copy {
                    if state.role == Role::View {
                        panel.notice("只读成员不能起草提案");
                        return;
                    }
                    if !self.draft.is_empty() {
                        panel.notice("草稿不为空，已保留原稿");
                        return;
                    }
                    let Some(p) = state.proposals.iter().find(|p| p.id == id) else {
                        return;
                    };
                    self.draft.clone_from(&p.text);
                }
                self.show_board(Some(id), !copy);
                if copy {
                    self.notice = "已复制到草稿，尚未发送".into();
                }
            }
            _ => panel.key(state, event, size),
        }
    }

    fn can_write(&self, state: &State) -> bool {
        !self.protected
            && state.role == Role::Edit
            && state.frame.as_ref().is_some_and(|f| f.writable)
            && !taken(state)
    }

    fn focus_request(&mut self, state: &State) -> Option<Request> {
        if self.review.is_some() || self.paused || self.protected {
            return None;
        }
        let held = state.focus.as_ref();
        if held.is_some_and(|f| !f.mine)
            || state.role != Role::Edit
            || (held.is_none() && (!state.frame.as_ref()?.writable || self.mode == Mode::Check))
        {
            return None;
        }
        self.mode = Mode::Proposal;
        self.notice.clear();
        Some(Request::Focus {
            acquire: held.is_none(),
        })
    }

    fn selection(&self, state: &State) -> Option<usize> {
        state
            .proposals
            .iter()
            .position(|p| Some(p.id) == self.selected)
            .or_else(|| state.proposals.len().checked_sub(1))
    }

    fn event(&mut self, state: &State, event: Event, step: usize) -> Option<Request> {
        use Event::{Control, Key as Press};
        let frame = state.frame.as_ref()?;
        let editable = self.can_write(state);
        let selected = self.selection(state);
        self.notice.clear();
        let input = match event {
            Control('q') => {
                self.quit = true;
                None
            }
            Control('c') if self.mode != Mode::Key => {
                if self.review.take().is_none() && !self.details {
                    self.quit = self.draft.is_empty() && self.mode == Mode::Proposal;
                    self.draft.clear();
                }
                self.mode = Mode::Proposal;
                self.details = false;
                None
            }
            e if self.mode == Mode::Key && editable => {
                self.mode = Mode::Proposal;
                Some(mirror::key_input(e)?)
            }
            Press(k) if self.review.is_some() => return self.review_key(frame, k, step),
            _ if self.review.is_some() => None,
            Press(Key::End) => {
                self.review = None;
                self.left = 0;
                None
            }
            Press(Key::Left) => {
                self.left = self.left.saturating_sub(8);
                None
            }
            Press(Key::Right) => {
                self.left = (self.left + 8).min(frame.cols.saturating_sub(1));
                None
            }
            Press(Key::PageUp) if self.details => {
                self.detail_top = self.detail_top.saturating_sub(step);
                None
            }
            Press(Key::PageDown) if self.details => {
                self.detail_top = (self.detail_top + step).min(wire::MAX_INPUT_TEXT);
                None
            }
            Press(Key::PageUp) => {
                self.mode = Mode::Proposal;
                return self.review_key(frame, Key::PageUp, step);
            }
            Press(Key::Tab) => {
                self.details = !self.details;
                self.detail_top = 0;
                self.mode = Mode::Proposal;
                self.selected = selected.map(|i| state.proposals[i].id);
                None
            }
            Press(k @ (Key::Up | Key::Down)) => {
                self.detail_top = 0;
                let i = selected?;
                let count = state.proposals.len();
                let next = if matches!(k, Key::Up) {
                    i + count - 1
                } else {
                    i + 1
                };
                self.selected = Some(state.proposals[next % count].id);
                None
            }
            Control('d') if self.details && state.role == Role::Edit && !self.protected => {
                let id = self.selected?;
                if state.proposals.iter().any(|p| p.id == id) {
                    return Some(Request::Resolve { id });
                }
                None
            }
            _ if state.role == Role::View => None,
            Control('y') if self.draft.is_empty() => {
                self.draft = state.proposals.get(selected?)?.text.clone();
                self.details = false;
                self.mode = Mode::Proposal;
                self.notice = "已复制到草稿，尚未发送".into();
                None
            }
            Control('e') if editable => {
                self.details = false;
                self.mode = match self.mode {
                    Mode::Proposal => Mode::Text,
                    Mode::Text => Mode::Submit,
                    _ => Mode::Proposal,
                };
                None
            }
            Control('r') if editable => {
                self.details = false;
                self.mode = Mode::Key;
                None
            }
            Press(Key::Backspace) => {
                if let Some((i, _)) = self.draft.grapheme_indices(true).next_back() {
                    self.draft.truncate(i);
                }
                None
            }
            Control('u') => {
                self.draft.clear();
                self.mode = Mode::Proposal;
                None
            }
            Event::Text(t)
                if self.draft.len() + t.len() <= wire::MAX_INPUT_TEXT
                    && t.chars()
                        .all(|c| matches!(c, '\n' | '\t') || !wire::unsafe_character(c)) =>
            {
                self.draft.push_str(&t);
                self.details = false;
                None
            }
            Press(Key::Enter) if !self.draft.trim().is_empty() && self.mode == Mode::Proposal => {
                return Some(Request::Propose {
                    text: self.draft.clone(),
                    turn: state.turn,
                });
            }
            Press(Key::Enter)
                if editable
                    && !self.draft.is_empty()
                    && matches!(self.mode, Mode::Text | Mode::Submit) =>
            {
                let input = Input::Text {
                    text: self.draft.clone(),
                    submit: self.mode == Mode::Submit,
                };
                if !input.valid() {
                    self.notice = "仅支持单行输入，换行或制表符可用于提议".into();
                    return None;
                }
                Some(input)
            }
            Event::Text(_) | Event::Invalid => {
                if self.mode != Mode::Proposal {
                    self.mode = Mode::Check;
                }
                self.notice = "已忽略不支持的按键或过长的粘贴".into();
                None
            }
            _ => None,
        };
        input.map(|input| Request::Write {
            input,
            turn: state.turn,
            generation: frame.generation,
            alternate: frame.alternate,
        })
    }
}

// Include the prompt in a mostly empty PTY even if the guest window is
// shorter. If a full-screen editor has text below its cursor, follow it.
fn live_end(rows: &[impl AsRef<[Run]>], height: usize) -> usize {
    let cursor = rows
        .iter()
        .position(|row| row.as_ref().iter().any(|r| r.3 & 16 != 0));
    let used = rows.iter().rposition(|row| {
        row.as_ref()
            .iter()
            .any(|r| !r.0.trim().is_empty() || r.3 & 16 != 0)
    });
    let end = height.max(used.map_or(0, |i| i + 1)).min(rows.len());
    cursor.map_or(end, |i| end.min(i + height))
}

pub(super) fn slice(text: &str, left: usize, width: usize) -> &str {
    if text.is_ascii() {
        return &text[left.min(text.len())..(left + width).min(text.len())];
    }
    let mut start = 0;
    let mut x = 0;
    for (i, g) in text.grapheme_indices(true) {
        let end = x + g.width();
        if end > left + width {
            return &text[start..i];
        }
        if x < left {
            start = i + g.len();
        }
        x = end;
    }
    &text[start..]
}

// Reconstruct only allowed SGR attributes. Run data and all peer-provided
// strings have been checked for control characters before rendering.
fn paint(row: &[Run], mut left: usize, mut width: usize) -> String {
    let mut line = String::new();
    for Run(text, fg, bg, flags) in row {
        let cells = text.width();
        if left >= cells {
            left -= cells;
            continue;
        }
        let visible = slice(text, left, width);
        line.push_str("\x1b[0");
        for (mask, style) in [(1, 1), (2, 2), (4 | 16, 7), (8, 4), (32, 3)] {
            if flags & mask != 0 {
                let _ = write!(line, ";{style}");
            }
        }
        for (tag, &c) in [(38, fg), (48, bg)] {
            if c > 255 {
                let _ = write!(
                    line,
                    ";{tag};2;{};{};{}",
                    (c >> 16) & 255,
                    (c >> 8) & 255,
                    c & 255
                );
            } else if c >= 0 {
                let _ = write!(line, ";{tag};5;{c}");
            }
        }
        line.push('m');
        line.push_str(visible);
        if cells - left >= width {
            break;
        }
        width -= cells - left;
        left = 0;
    }
    line
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut x = 0;
    for c in text.graphemes(true) {
        let graph = if c == "\t" { "  " } else { c };
        if c == "\n" || x + graph.width() > width {
            rows.push(String::new());
            x = 0;
        }
        if c != "\n" && graph.width() <= width {
            x += graph.width();
            rows.last_mut().unwrap().push_str(graph);
        }
    }
    rows
}

impl View {
    fn render(&mut self, state: &State, (cols, rows): (usize, usize)) -> Vec<String> {
        let frame = state.frame.as_ref().unwrap();
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(5);
        use ui::Tone;
        let line = |tone: Tone, text: &str| ui::style(tone, &ui::fit(text, width));
        if height == 0 || width < 12 {
            let text = if self.screen == Screen::MirrorBoard {
                "^G 返回镜像  ^Q 退出"
            } else {
                "^Q 退出 · 请放大窗口"
            };
            let mut lines = vec![line(Tone::Strong, text)];
            lines.resize(rows, String::new());
            return lines;
        }
        let mut lines = Vec::with_capacity(rows);
        lines.push(self.board_bar(state, width));
        let proposal = self.selection(state).map(|i| &state.proposals[i]);
        let focus = match &state.focus {
            Some(f) if f.mine => "专注输入 · ^T 释放  ".into(),
            Some(f) => format!("{} 专注中  ", f.holder),
            None if self.can_write(state) => "^T 专注  ".into(),
            None => String::new(),
        };
        let members = format!(
            "{focus}在线 {}  {}",
            state.members.len(),
            state.members.join("  ·  ")
        );
        lines.push(line(Tone::Heading, &members));
        if self.details {
            if let Some(p) = proposal {
                let wrapped = wrap(&p.text, width);
                self.detail_top = self.detail_top.min(wrapped.len().saturating_sub(height));
                lines.extend(wrapped[self.detail_top..].iter().take(height).cloned());
            }
        } else {
            let (all, end) = match &self.review {
                Some(r) => (&r.rows, r.rows.len().saturating_sub(r.offset)),
                None => (&frame.rows, live_end(&frame.rows, height)),
            };
            lines.extend(
                all[end.saturating_sub(height)..end]
                    .iter()
                    .map(|r| paint(r, self.left, width)),
            );
        }
        lines.resize(height + 2, String::new());
        let summary = if let Some(p) = proposal {
            format!(
                "↑↓ 提案 {} · #{} {} @{}  {}",
                state.proposals.len(),
                p.id,
                p.author,
                p.turn,
                p.text.replace(['\n', '\t'], " ")
            )
        } else {
            if state.role == Role::View {
                "暂无提案 · 可回看终端历史".into()
            } else {
                "暂无提案 · 在下方写下想法，回车发布".into()
            }
        };
        if self.notice.is_empty() {
            lines.push(line(Tone::Hint, &summary));
        } else {
            lines.push(line(Tone::Hint, &format!("{}  ·  {summary}", self.notice)));
        }
        if let Some(review) = &self.review {
            let change = if review.new_output {
                "新输出 · "
            } else {
                ""
            };
            lines.push(line(
                Tone::Quiet,
                &format!(" 回看 · 只读 · {change}向上 {} 行 ", review.offset),
            ));
            lines.push(ui::style(
                Tone::Heading,
                &ui::hints(
                    width,
                    &[
                        "End 实时",
                        "↑↓ 逐行",
                        "PgUp/PgDn 翻页",
                        "←→ 平移",
                        "^B 全屏",
                    ],
                ),
            ));
        } else {
            let label = match self.mode {
                Mode::Proposal if state.role == Role::View => "只读",
                Mode::Proposal => "提案",
                Mode::Text => "仅文字",
                Mode::Submit => "文字+回车",
                Mode::Key => "下一按键发送到终端 · 空格取消",
                Mode::Check => "暂停 · ^E 切回提议",
            };
            let draft = self.draft.replace('\n', "↵").replace('\t', "→");
            let left = draft
                .width()
                .saturating_sub(width.saturating_sub(label.width() + 6));
            let preview = slice(&draft, left, width);
            lines.push(line(
                if self.mode == Mode::Proposal {
                    Tone::Strong
                } else {
                    Tone::Alert
                },
                &if state.role == Role::View {
                    " 只读 · 可浏览输出和提案".to_owned()
                } else {
                    format!(" {label} › {preview}▏")
                },
            ));
            let hint = if self.paused {
                "^G 核对后继续  ^Q 退出"
            } else if self.details {
                match state.role {
                    Role::Edit if !self.protected => {
                        "Tab 返回  ^Y 复制到草稿  ^D 移除提案  PgUp/PgDn 翻页  ^Q 退出"
                    }
                    Role::Edit | Role::Propose => {
                        "Tab 返回  ^Y 复制到草稿  PgUp/PgDn 翻页  ^Q 退出"
                    }
                    Role::View => "Tab 返回  PgUp/PgDn 翻页  ^Q 退出",
                }
            } else if state.role == Role::View {
                "^Q 退出  PgUp 回看  ←→ 平移  Tab 提案"
            } else if self.can_write(state) {
                match self.mode {
                    Mode::Proposal => {
                        "Enter 发布提案 · 不执行  ^P 列表  Tab 详情  ^E 切模式  ^R 单键  PgUp 回看  ^U 清空"
                    }
                    Mode::Text => "Enter 发送文字 · 不回车  ^E 切模式  ^U 清空",
                    Mode::Submit => "Enter 发送并回车 · 可能执行命令  ^E 返回提案  ^U 清空",
                    Mode::Key => "下一按键发送到源终端  空格取消",
                    Mode::Check => "^E 返回提案  ^U 清空",
                }
            } else {
                "Enter 发布提案 · 不执行  ^P 列表  Tab 详情  PgUp 回看  ^U 清空"
            };
            lines.push(line(Tone::Heading, hint));
        }
        lines
    }

    fn perform(
        &mut self,
        client: &mut Client,
        poller: &mut super::stream::Poller,
        state: &mut State,
        action: Request,
        step: usize,
    ) -> RemoteResult<()> {
        let history = matches!(action, Request::History { .. });
        let writing = matches!(action, Request::Write { .. });
        let (clear, notice) = match action {
            Request::Propose { .. } => (true, "提议已发布"),
            Request::Write {
                input: Input::Key { .. } | Input::Chord { .. },
                ..
            } => (false, "按键已发送"),
            Request::Write { .. } => (true, "已发送到终端"),
            Request::Focus { acquire: true } => (false, "已专注 · 30 秒无输入自动释放"),
            Request::Focus { acquire: false } => (false, "已释放专注"),
            _ => (false, "提案已移除"),
        };
        if let Some(search) = &mut self.search {
            debug_assert!(history);
            return match client.exchange(action)? {
                Response::History(page) => {
                    search.older(page);
                    Ok(())
                }
                Response::Error { message } => {
                    search.error(message);
                    Ok(())
                }
                _ => Err("unexpected search response".into()),
            };
        }
        self.mode = Mode::Proposal;
        match poller.act(client, state, action)? {
            Response::History(page) if history => {
                self.review
                    .as_mut()
                    .ok_or("unexpected history page")?
                    .older(page, step);
            }
            Response::Ok if !history => {
                if self.screen != Screen::Mirror {
                    if clear {
                        self.draft.clear();
                    }
                    self.selected = None;
                    self.details = false;
                    self.notice = notice.into();
                }
            }
            Response::Error { message } => {
                if writing {
                    self.mode = Mode::Check;
                }
                self.notice = message;
            }
            _ => return Err("invalid session acknowledgment".into()),
        }
        Ok(())
    }
}

fn taken(state: &State) -> bool {
    state.focus.as_ref().is_some_and(|f| !f.mine)
}

pub(super) fn run(
    mut client: Client,
    mut state: State,
    endpoint: Option<Arc<Endpoint>>,
) -> RemoteResult<()> {
    let mirror = endpoint.is_some();
    if state.frame.is_none() {
        return Err("missing initial shared frame".into());
    }
    let stopped = Arc::new(AtomicBool::new(false));
    for signal in [
        signal::SIGHUP,
        signal::SIGINT,
        signal::SIGTERM,
        signal::SIGQUIT,
        signal::SIGTSTP,
    ] {
        flag::register(signal, stopped.clone())?;
    }
    let tty = Tty::enter()?;
    let mut view = View {
        screen: if mirror {
            Screen::Mirror
        } else {
            Screen::Board
        },
        ..View::default()
    };
    loop {
        let uncertain = match connected(client, &mut state, &mut view, &tty, &stopped, mirror)? {
            Exit::Closed => return Ok(()),
            Exit::Disconnected { uncertain } => uncertain,
        };
        let Some(endpoint) = &endpoint else {
            return Err("session disconnected".into());
        };
        // Drop local copies of the old session before waiting for a rejoin.
        view.reconnected(uncertain);
        let Some((new_client, fresh)) =
            reconnect::recover(endpoint, &state, &tty, &stopped, uncertain)?
        else {
            return Ok(());
        };
        client = new_client;
        state = fresh;
    }
}

enum Exit {
    Closed,
    Disconnected { uncertain: bool },
}

fn connected(
    mut client: Client,
    state: &mut State,
    view: &mut View,
    tty: &Tty,
    stopped: &AtomicBool,
    mirror: bool,
) -> RemoteResult<Exit> {
    let mut keyboard = Keyboard::default();
    let mut last = Vec::new();
    let mut last_size = (0, 0);
    let mut last_grid: Option<mirror::Grid> = None;
    let mut redraw = true;
    let local = matches!(client, Client::Local(_));
    let scrolling = mirror && mirror::supports_scroll();
    let interval = |view: &View, active: Instant| {
        if view.overlay() {
            return Duration::from_millis(220);
        }
        Duration::from_millis(match view.screen {
            Screen::Mirror if active.elapsed() < Duration::from_secs(2) => {
                if local {
                    25
                } else {
                    35
                }
            }
            Screen::Mirror => 85,
            _ => 220,
        })
    };
    let mut active = Instant::now();
    view.replay
        .observe(state.frame.as_ref().unwrap(), None, active);
    let mut poller = super::stream::Poller::with_presence();
    let mut poll_at = active + interval(view, active);
    let mut pending = false;
    let mut expected = None;
    let mut waiting: Option<Instant> = None;
    let mut blocked = false;
    while !view.quit && !stopped.load(Ordering::Acquire) {
        if Instant::now() >= poll_at {
            let requested = Instant::now();
            let response = match poller.poll(&mut client, state) {
                Ok(response) => response,
                Err(_) if mirror => return Ok(Exit::Disconnected { uncertain: false }),
                Err(error) => return Err(error),
            };
            if matches!(response, Response::State(_) | Response::Unchanged)
                && let Some(since) = waiting.take()
            {
                if blocked || since.elapsed() >= STALLED {
                    keyboard = Keyboard::default();
                    tty.discard_input()?;
                    view.close_overlays();
                    view.paused = true;
                    if view.notice == WAITING || view.notice.is_empty() {
                        view.notice = "画面已恢复 · ^G 继续 · 暂停期间输入已丢弃".into();
                    }
                } else if view.notice == WAITING {
                    view.notice.clear();
                }
                blocked = false;
                redraw = true;
            }
            match response {
                Response::Unchanged => (),
                Response::Busy => {
                    let since = waiting.get_or_insert(requested);
                    if since.elapsed() >= STALLED
                        || pending
                        || !keyboard.bytes.is_empty()
                        || view.mode != Mode::Proposal
                    {
                        blocked = true;
                        if view.mode != Mode::Check {
                            view.mode = Mode::Proposal;
                        }
                        expected = None;
                        pending = false;
                        keyboard = Keyboard::default();
                    }
                    if !view.paused && view.mode != Mode::Check {
                        view.notice = WAITING.into();
                    }
                    redraw = true;
                }
                Response::State(mut update) => {
                    let frame = state.frame.as_ref().unwrap();
                    if state.id != update.id
                        || state.title != update.title
                        || state.role != update.role
                        || state.turn > update.turn
                    {
                        return Err("shared session changed".into());
                    }
                    let changed = update
                        .frame
                        .as_ref()
                        .is_some_and(|f| f.revision != frame.revision);
                    let first_output = changed
                        && view
                            .review
                            .as_mut()
                            .is_some_and(|r| !std::mem::replace(&mut r.new_output, true));
                    if view.search.is_none() && !view.replay.active() {
                        if view.frozen() {
                            redraw |= first_output;
                        } else {
                            redraw |= update.frame.is_some()
                                || update.focus != state.focus
                                || update.presence != state.presence
                                || update.turn != state.turn
                                || update.proposals != state.proposals
                                || update.members != state.members;
                        }
                    }
                    let next = update.frame.as_ref().unwrap_or(frame);
                    if update.frame.is_some() || update.turn != state.turn {
                        active = Instant::now();
                    }
                    if frame.writable != next.writable
                        && view.screen == Screen::Mirror
                        && !view.protected
                    {
                        // Never interpret buffered text from a read-only
                        // interval as fresh input after the grant returns.
                        keyboard = Keyboard::default();
                        tty.discard_input()?;
                        pending = false;
                        expected = None;
                        if next.writable {
                            // Make the explicit resume prompt visible even
                            // if a local overlay was active at the time.
                            view.close_overlays();
                            redraw = true;
                            view.paused = true;
                            view.mode = Mode::Proposal;
                            view.notice = "输入已恢复 · ^G 核对后继续".into();
                        } else if !view.paused && view.mode != Mode::Check {
                            view.notice.clear();
                        }
                    }
                    if let Some(turn) = expected.take()
                        && (turn != update.turn || frame.alternate != next.alternate)
                        && pending
                    {
                        view.mode = Mode::Check;
                        view.notice = "输入目标已变，后续按键未发送".into();
                        keyboard.bytes.clear();
                        pending = false;
                        redraw = true;
                    }
                    if matches!(view.mode, Mode::Text | Mode::Submit | Mode::Key)
                        && (state.turn != update.turn
                            || state.focus != update.focus
                            || frame.generation != next.generation
                            || frame.alternate != next.alternate
                            || !next.writable
                            || update.role != Role::Edit)
                    {
                        view.mode = Mode::Check;
                        view.notice = "目标或输入已变化，请核对后重新选择模式".into();
                    }
                    if let Some(id) = view.selected
                        && !update.proposals.iter().any(|p| p.id == id)
                    {
                        view.selected = None;
                        view.details = false;
                    }
                    if update.frame.is_none() {
                        update.frame = state.frame.take();
                    }
                    *state = update;
                }
                // A failed poll is terminal. A revoked guest must not keep
                // seeing a cached grid or proposal text on the board either.
                Response::Error { .. } => return Ok(Exit::Closed),
                _ => return Err("unexpected session response".into()),
            }
            let now = Instant::now();
            if view
                .replay
                .observe(state.frame.as_ref().unwrap(), poller.mapping.as_ref(), now)
            {
                redraw |= view.search.is_none();
            }
            poll_at = now + interval(view, active);
        }
        let size = ui::size();
        if redraw || size != last_size {
            // Typing, notices and presence changes often update only the
            // header. Keep the painted rows until the source grid changes.
            // A resize or a different page always invalidates this cache.
            if size != last_size
                || view.screen != Screen::Mirror
                || view.overlay()
                || (waiting.is_some() && blocked)
            {
                last_grid = None;
            }
            let header_only = last_grid
                .as_ref()
                .is_some_and(|grid| grid.revision == state.frame.as_ref().unwrap().revision);
            let can_shift = scrolling
                && last_grid.is_some()
                && !header_only
                && !state.frame.as_ref().unwrap().alternate;
            let lines = if header_only {
                vec![view.mirror_bar(state, size.0.saturating_sub(1))]
            } else if waiting.is_some() && blocked {
                let mut lines = vec![String::new(); size.1];
                lines[0] = ui::style(
                    ui::Tone::Alert,
                    &ui::fit(
                        " 等待源窗格 · 输入已暂停    ^Q 退出 ",
                        size.0.saturating_sub(1),
                    ),
                );
                if size.1 > 2 {
                    lines[2] = ui::fit("  正在自动刷新，原草稿已保留。", size.0.saturating_sub(1));
                }
                lines
            } else if let Some(search) = &view.search {
                search.lines(size)
            } else if view.replay.active() {
                view.replay.lines(size)
            } else if view.info.is_some() {
                view.info_lines(state, size)
            } else if let Some(panel) = &mut view.panel {
                panel.lines(state, size)
            } else if let Some(review) = view.review.as_ref().filter(|r| r.full) {
                review.lines(size, view.left, &view.notice)
            } else if view.screen == Screen::Mirror {
                let previous = last_grid
                    .as_ref()
                    .zip(poller.mapping.as_ref())
                    .map(|(grid, mapping)| (grid, last.as_slice(), mapping));
                let (grid, lines) = view.mirror_lines(state, size, previous);
                last_grid = Some(grid);
                lines
            } else {
                view.render(state, size)
            };
            let mut output = String::new();
            if size != last_size {
                last.clear();
                output.push_str("\x1b[2J");
            }
            let shift = if can_shift {
                mirror::upward_shift(&last, &lines)
            } else {
                0
            };
            if shift > 0 {
                let _ = write!(output, "\x1b[2;1H\x1b[{shift}M");
            }
            for (i, line) in lines.iter().enumerate() {
                let old = if i == 0 { 0 } else { i + shift };
                if last.get(old) != Some(line) {
                    let _ = write!(output, "\x1b[{};1H\x1b[2K{line}\x1b[0m", i + 1);
                }
            }
            if !output.is_empty() {
                let mut out = io::stdout().lock();
                out.write_all(output.as_bytes())?;
                out.flush()?;
            }
            if header_only {
                last[0] = lines.into_iter().next().unwrap();
            } else {
                last = lines;
            }
            last_size = size;
            redraw = false;
        }
        let escape = keyboard.bytes == b"\x1b";
        let timeout = if escape {
            35
        } else {
            poll_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 50) as i32
        };
        // Drain the bounded read before accepting more input. A lone ESC
        // still needs its short wait for a fragmented terminal key sequence.
        if (!pending || escape)
            && let Err(e) = tty.read(&mut keyboard.bytes, timeout)
        {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        pending = false;
        let mut single = if escape && keyboard.bytes == b"\x1b" {
            keyboard.bytes.clear();
            Some(Event::Key(Key::Escape))
        } else {
            None
        };
        let step = size
            .1
            .saturating_sub(if view.frozen() { 2 } else { 5 })
            .max(1);
        while let Some(event) = single.take().or_else(|| keyboard.next()) {
            redraw = true;
            if waiting.is_some() {
                blocked = true;
                if matches!(event, Event::Control('q' | '}')) {
                    view.quit = true;
                    break;
                }
                continue;
            }
            if view.info.is_some() || view.panel.is_some() {
                if view.info.is_some() {
                    view.info_key(state, event, size.1);
                } else {
                    view.panel_key(state, event, size);
                }
                if (view.info.is_none() && view.panel.is_none()) || view.quit {
                    keyboard = Keyboard::default();
                    tty.discard_input()?;
                    poll_at = Instant::now();
                    break;
                }
                continue;
            }
            if let Some(search) = &mut view.search {
                match event {
                    Event::Control('q' | '}') => {
                        view.quit = true;
                        break;
                    }
                    Event::Control('y') => {
                        if !search.quote(&mut view.draft) {
                            continue;
                        }
                        view.show_board(None, false);
                        view.notice = "已引用到草稿，尚未发布".into();
                        keyboard = Keyboard::default();
                        tty.discard_input()?;
                        poll_at = Instant::now();
                        break;
                    }
                    Event::Control('f' | 'c') | Event::Key(Key::Escape) => {
                        view.search = None;
                        keyboard = Keyboard::default();
                        tty.discard_input()?;
                        poll_at = Instant::now();
                        break;
                    }
                    _ => {
                        if let Some(action) = search.key(event) {
                            if let Err(error) =
                                view.perform(&mut client, &mut poller, state, action, step)
                            {
                                if mirror {
                                    return Ok(Exit::Disconnected { uncertain: false });
                                }
                                return Err(error);
                            }
                            pending = !keyboard.bytes.is_empty();
                            poll_at = Instant::now();
                            break;
                        }
                    }
                }
                continue;
            }
            if view.replay.active() {
                let searching = view.replay.searching();
                view.replay_key(state, event, size);
                if !view.replay.active() || view.quit || (searching && !view.replay.searching()) {
                    keyboard = Keyboard::default();
                    tty.discard_input()?;
                    poll_at = Instant::now();
                    break;
                }
                continue;
            }
            if matches!(event, Event::Control('f')) && !view.paused {
                view.search = Some(search::Search::new(
                    state.frame.as_ref().unwrap(),
                    view.review.as_ref(),
                    state.role,
                ));
                view.disarm();
                poll_at = Instant::now();
                continue;
            }
            if view.frozen() {
                let key = match event {
                    Event::Control('q' | '}') => {
                        view.quit = true;
                        break;
                    }
                    Event::Control('b' | 'c') => Key::Escape,
                    Event::Key(k) => k,
                    _ => continue,
                };
                if let Some(action) = view.review_key(state.frame.as_ref().unwrap(), key, step) {
                    if let Err(error) = view.perform(&mut client, &mut poller, state, action, step)
                    {
                        if mirror {
                            return Ok(Exit::Disconnected { uncertain: false });
                        }
                        return Err(error);
                    }
                    pending = !keyboard.bytes.is_empty();
                    poll_at = Instant::now();
                    break;
                }
                if !view.frozen() {
                    keyboard = Keyboard::default();
                    tty.discard_input()?;
                    poll_at = Instant::now();
                    break;
                }
                continue;
            }
            if let Event::Control(key @ ('o' | 'b' | 'p' | 'n')) = event
                && !view.paused
            {
                view.disarm();
                match key {
                    'o' => view.info = Some(0),
                    'p' => view.panel = Some(proposals::Panel::new(state, view.selected)),
                    'n' => {
                        // End always lands on a live, unarmed screen, even
                        // when entering from a scrolled proposal board.
                        view.close_overlays();
                        view.details = false;
                        view.replay
                            .open(state.frame.as_ref().unwrap(), Instant::now());
                    }
                    _ => view.freeze(state.frame.as_ref().unwrap()),
                }
                poll_at = Instant::now();
                break;
            }
            if mirror || view.paused {
                match event {
                    Event::Control('}' | 'q') => {
                        view.quit = true;
                        break;
                    }
                    Event::Control('g') if view.paused => {
                        view.paused = false;
                        if view.mode != Mode::Check {
                            view.notice.clear();
                        }
                        // Require a separate read after explicit confirmation.
                        keyboard = Keyboard::default();
                        tty.discard_input()?;
                        poll_at = Instant::now();
                        break;
                    }
                    _ if view.paused => continue,
                    Event::Control('g') => {
                        view.toggle_mirror();
                        poll_at = Instant::now();
                        if view.screen == Screen::Mirror {
                            // A return to direct input requires a fresh read.
                            keyboard = Keyboard::default();
                            tty.discard_input()?;
                            break;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            let action = if matches!(event, Event::Control('t')) {
                view.focus_request(state)
            } else if view.screen == Screen::Mirror {
                view.direct(state, event)
            } else {
                view.event(state, event, step)
            };
            if let Some(mut action) = action {
                if view.screen == Screen::Mirror && matches!(action, Request::Write { .. }) {
                    // One read containing text immediately followed by Enter
                    // is a single PTY admission, including on a Codex prompt.
                    if let Request::Write {
                        input: Input::Text { submit, .. },
                        ..
                    } = &mut action
                        && keyboard.bytes.first() == Some(&13)
                    {
                        keyboard.bytes.remove(0);
                        *submit = true;
                    }
                    expected = Some(state.turn + 1);
                }
                let writing = matches!(action, Request::Write { .. });
                if let Err(error) = view.perform(&mut client, &mut poller, state, action, step) {
                    if mirror {
                        return Ok(Exit::Disconnected { uncertain: true });
                    }
                    return Err(error);
                }
                if writing && view.mode == Mode::Check {
                    // Preserve the refusal reason and discard the entire
                    // burst, including a queued Enter or mode switch.
                    expected = None;
                    keyboard = Keyboard::default();
                    tty.discard_input()?;
                }
                pending = !keyboard.bytes.is_empty();
                poll_at = Instant::now();
                break;
            }
            if view.quit {
                break;
            }
        }
    }
    Ok(Exit::Closed)
}

#[cfg(test)]
mod tests {
    use super::super::Proposal;
    use super::*;

    pub(super) fn cells(line: &str) -> usize {
        let mut visible = String::new();
        let mut escape = false;
        for ch in line.chars() {
            if ch == '\x1b' {
                escape = true;
            } else if escape {
                escape = ch != 'm';
            } else {
                visible.push(ch);
            }
        }
        visible.width()
    }

    pub(super) fn state(role: Role) -> State {
        let mut rows = vec![vec![]; 29];
        rows[1] = vec![
            Run("主机提示".into(), 13, -1, 1),
            Run(" ".into(), -1, -1, 16),
        ];
        State {
            id: "1".repeat(32),
            title: "测试".into(),
            focus: None,
            role,
            turn: 7,
            members: vec!["alice".into()],
            presence: None,
            proposals: vec![Proposal {
                id: 8,
                turn: 6,
                author: "alice".into(),
                text: "方案".into(),
            }],
            frame: Some(wire::Frame {
                rows,
                cols: 80,
                history: 0,
                alternate: false,
                generation: 1,
                writable: role == Role::Edit,
                revision: "0".repeat(16),
                clipped: false,
                history_cursor: "older".into(),
                codex: None,
            }),
        }
    }

    #[test]
    fn info_page_guards_local_commands_but_preserves_the_proposal_workflow() {
        let mut session = state(Role::Edit);
        let mut view = View {
            screen: Screen::MirrorBoard,
            info: Some(0),
            draft: "未发布".into(),
            ..View::default()
        };
        session.focus = Some(super::super::Focus {
            holder: "alice".into(),
            mine: true,
        });
        view.info_key(&session, Event::Key(Key::Tab), 24);
        assert!(!view.protected);
        session.focus = None;
        view.info_key(&session, Event::Key(Key::Tab), 24);
        assert!(view.protected && !view.can_write(&session));
        assert!(
            !view
                .info_lines(&session, (80, 24))
                .join("")
                .contains("Ctrl+E")
        );
        view.info_key(&session, Event::Key(Key::Escape), 24);
        assert!(view.info.is_none() && view.focus_request(&session).is_none());
        for event in [
            Event::Control('e'),
            Event::Control('r'),
            Event::Key(Key::Tab),
            Event::Control('d'),
            Event::Key(Key::Tab),
        ] {
            assert!(view.event(&session, event, 5).is_none());
        }
        assert!(
            matches!(view.event(&session, Event::Key(Key::Enter), 5), Some(Request::Propose { text, .. }) if text == "未发布")
        );
        view.toggle_mirror();
        assert!(view.direct(&session, Event::Key(Key::Enter)).is_none());
    }

    #[test]
    fn only_a_local_menu_may_consume_mouse_reports() {
        let mut keyboard = Keyboard::default();
        keyboard.bytes.extend_from_slice(b"\x1b[<0;10;12M");
        assert!(matches!(keyboard.next(), Some(Event::Invalid)));
        keyboard.mouse = true;
        keyboard.bytes.extend_from_slice(b"\x1b[<0;10;");
        assert!(keyboard.next().is_none());
        keyboard
            .bytes
            .extend_from_slice(b"12M\x1b[<0;10;12m\x1b[<2;10;12M");
        assert!(matches!(keyboard.next(), Some(Event::Pointer(_))));
        assert!(matches!(keyboard.next(), Some(Event::Pointer(_))));
        assert!(matches!(keyboard.next(), Some(Event::Invalid)));
        keyboard
            .bytes
            .extend_from_slice(b"\x1b[200~\x1b[<0;10;12M\x1b[201~");
        assert!(matches!(keyboard.next(), Some(Event::Text(_))));
    }

    #[test]
    fn focus_controls_are_local_and_another_writer_never_receives_my_return() {
        let mut state = state(Role::Edit);
        let mut view = View {
            screen: Screen::Mirror,
            draft: "保留这份草稿".into(),
            ..View::default()
        };
        assert!(matches!(
            view.focus_request(&state),
            Some(Request::Focus { acquire: true })
        ));
        state.focus = Some(super::super::Focus {
            holder: "alice".into(),
            mine: false,
        });
        assert!(view.focus_request(&state).is_none());
        assert!(view.direct(&state, Event::Key(Key::Enter)).is_none());
        view.toggle_mirror();
        assert!(view.event(&state, Event::Control('e'), 1).is_none());
        assert!(matches!(view.event(&state, Event::Key(Key::Enter), 1),
            Some(Request::Propose { text, .. }) if text == "保留这份草稿"));
        state.focus.as_mut().unwrap().mine = true;
        assert!(matches!(
            view.focus_request(&state),
            Some(Request::Focus { acquire: false })
        ));
    }

    #[test]
    fn mirror_writes_require_both_permissions_and_never_consume_the_board_draft() {
        let mut view = View {
            screen: Screen::MirrorBoard,
            draft: "未提交的想法".into(),
            ..View::default()
        };
        view.toggle_mirror();
        for role in [Role::View, Role::Propose, Role::Edit] {
            let mut session = state(role);
            for writable in [false, true] {
                session.frame.as_mut().unwrap().writable = writable;
                let can_write = writable && role == Role::Edit;
                assert_eq!(
                    matches!(view.direct(&session, Event::Text("中文".into())),
                        Some(Request::Write {
                            input: Input::Text { text, submit: false },
                            turn: 7, generation: 1, alternate: false
                        }) if text == "中文"),
                    can_write
                );
                assert_eq!(
                    matches!(
                        view.direct(&session, Event::Control('c')),
                        Some(Request::Write {
                            input: Input::Key { key: Key::CtrlC },
                            ..
                        })
                    ),
                    can_write
                );
            }
        }
        view.toggle_mirror();
        assert!(view.screen == Screen::MirrorBoard && view.mode == Mode::Proposal);
        assert_eq!(view.draft, "未提交的想法");
        assert!(view.render(&state(Role::Edit), (80, 14))[0].contains("^G 返回镜像"));
    }

    #[test]
    fn rejected_mirror_paste_also_blocks_the_following_enter_until_review() {
        let session = state(Role::Edit);
        for event in [
            Event::Text("第一行\n第二行".into()),
            Event::Text("a".repeat(wire::MAX_INPUT_TEXT + 1)),
            Event::Invalid,
        ] {
            let mut view = View {
                screen: Screen::Mirror,
                ..View::default()
            };
            assert!(view.direct(&session, event).is_none());
            assert!(view.direct(&session, Event::Key(Key::Enter)).is_none());
            assert!(view.mode == Mode::Check);
            view.toggle_mirror();
            view.toggle_mirror();
            assert!(view.direct(&session, Event::Key(Key::Up)).is_some());
        }
    }

    #[test]
    fn mirror_follows_the_cursor_in_a_small_viewport_without_scrolling_the_host() {
        let mut session = state(Role::Edit);
        let view = View {
            screen: Screen::Mirror,
            ..View::default()
        };
        let frame = session.frame.as_mut().unwrap();
        frame.history = 1;
        frame.rows[0] = vec![Run("history".into(), -1, -1, 0)];
        frame.rows[1] = vec![
            Run("abcdef".into(), -1, -1, 0),
            Run("宽".into(), -1, -1, 16),
        ];
        let (_, lines) = view.mirror_lines(&session, (8, 3), None);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("abcdef") && lines[1].ends_with('宽'));
        assert!(!lines.join("").contains("history"));
        let frame = session.frame.as_mut().unwrap();
        frame.alternate = true;
        frame.history = 0;
        frame.rows[0].clear();
        frame.history_cursor.clear();
        frame.rows.swap(1, 27);
        assert!(frame.valid());
        let (_, lines) = view.mirror_lines(&session, (4, 3), None);
        assert!(lines[1].contains("ef") && lines[1].ends_with('宽'));
        assert!(!lines[1].contains("abcd"));
    }

    #[test]
    fn cached_view_matches_full_paint_across_scroll_and_horizontal_cursor_motion() {
        use super::super::stream::{Index, Poller, Update};
        use std::os::unix::net::UnixStream;
        let mut current = state(Role::View);
        let mut poller = Poller::default();
        let view = View {
            screen: Screen::Mirror,
            ..View::default()
        };
        let row = |i| vec![Run(format!("第{i}行 abcdef"), i, -1, 1)];
        current.frame.as_mut().unwrap().rows = (0..9).map(row).collect();
        let size = (9, 6);
        for i in 1..=4 {
            let (grid, lines) = view.mirror_lines(&current, size, None);
            let old = current.frame.as_ref().unwrap();
            let mut next = old.clone();
            next.revision = format!("{i:016x}");
            next.rows.remove(0);
            let mut tail = row(i + 8);
            if i == 2 {
                tail.push(Run("宽".into(), -1, -1, 16));
            } else if i == 3 {
                next.rows.last_mut().unwrap().pop();
                next.history = 2;
            }
            next.rows.push(tail);
            let (frame, slots) =
                Index::new(&next).encode(&next, &old.revision, Some(&Index::new(old)));
            assert!(!slots.is_empty());
            let update = Update {
                id: current.id.clone(),
                base: old.revision.clone(),
                members: current.members.clone(),
                presence: None,
                focus: None,
                turn: current.turn,
                proposals: None,
                frame: Some(frame),
                slots,
            };
            let (reader, mut broker) = UnixStream::pair().unwrap();
            wire::send(&mut broker, &Response::Update(update), wire::MAX_REPLY).unwrap();
            let Response::State(new) = poller
                .poll(&mut Client::Local(reader), &mut current)
                .unwrap()
            else {
                panic!()
            };
            let cached = view.mirror_lines(
                &new,
                size,
                Some((&grid, &lines, poller.mapping.as_ref().unwrap())),
            );
            current = new;
            current.frame = Some(next);
            assert_eq!(cached.1, view.mirror_lines(&current, size, None).1);
        }
    }

    #[test]
    fn copying_or_resolving_never_types_and_views_are_read_only() {
        for role in [Role::View, Role::Propose, Role::Edit] {
            let state = state(role);
            let mut view = View::default();
            let mut act = |e| view.event(&state, e, 10);
            assert!(act(Event::Key(Key::Tab)).is_none());
            assert_eq!(
                matches!(act(Event::Control('d')), Some(Request::Resolve { id: 8 })),
                role == Role::Edit
            );
            assert!(act(Event::Control('y')).is_none());
            let proposal = act(Event::Key(Key::Enter));
            if role == Role::View {
                assert!(proposal.is_none());
            } else {
                assert!(
                    matches!(proposal, Some(Request::Propose { text, turn: 7 }) if text == "方案")
                );
            }
            assert!(act(Event::Control('e')).is_none());
            assert!(act(Event::Control('e')).is_none());
            assert_eq!(
                matches!(
                    act(Event::Key(Key::Enter)),
                    Some(Request::Write {
                        input: Input::Text { submit: true, .. },
                        turn: 7,
                        generation: 1,
                        alternate: false
                    })
                ),
                role == Role::Edit
            );
        }
    }

    #[test]
    fn history_freezes_the_screen_and_disarms_input() {
        let mut state = state(Role::Edit);
        let mut view = View::default();
        assert!(view.render(&state, (45, 10)).join("").contains("主机提示"));
        view.event(&state, Event::Control('r'), 5);
        assert!(matches!(
            view.event(&state, Event::Key(Key::PageUp), 5),
            Some(Request::Write {
                input: Input::Key { key: Key::PageUp },
                ..
            })
        ));
        assert!(
            matches!(view.event(&state, Event::Key(Key::PageUp), 5), Some(Request::History { cursor }) if cursor == "older")
        );
        view.review.as_mut().unwrap().new_output = true;
        assert!(
            view.render(&state, (40, 10))
                .join("")
                .contains("回看 · 只读 · 新输出")
        );
        state.frame.as_mut().unwrap().rows[1].clear();
        for event in [
            Event::Control('e'),
            Event::Text("draft".into()),
            Event::Key(Key::Enter),
        ] {
            assert!(view.event(&state, event, 5).is_none());
        }
        assert!(view.render(&state, (45, 10)).join("").contains("主机提示"));
        view.event(&state, Event::Key(Key::End), 5);
        assert!(!view.render(&state, (45, 10)).join("").contains("主机提示"));
    }

    #[test]
    fn fragmented_paste_never_submits_or_arms_a_key() {
        let mut keyboard = Keyboard::default();
        let data = "\x1b[200~网络\r\n\x05\x05\r\x1b[201~";
        for byte in &data.as_bytes()[..data.len() - 1] {
            keyboard.bytes.push(*byte);
            assert!(keyboard.next().is_none());
        }
        keyboard.bytes.push(b'~');
        let mut view = View::default();
        assert!(
            view.event(&state(Role::Edit), keyboard.next().unwrap(), 10)
                .is_none()
        );
        assert!(view.draft.is_empty() && view.mode == Mode::Proposal);
        assert!(keyboard.next().is_none());
        keyboard.bytes.extend(b"\x1b[200~");
        keyboard.bytes.extend(vec![b'x'; 8000]);
        assert!(keyboard.next().is_none() && keyboard.bytes.len() < 32);
        keyboard.bytes.extend(b"\x1b[201~");
        assert!(matches!(keyboard.next(), Some(Event::Invalid)));
    }

    #[test]
    fn clipping_keeps_graphemes_and_rebuilds_only_supported_styles() {
        assert_eq!(slice("a中e\u{301}👩‍💻", 1, 3), "中e\u{301}");
        assert_eq!(slice("a中e\u{301}👩‍💻", 0, 2), "a");
        assert_eq!(wrap("宽字\nA", 2), ["宽", "字", "A"]);
        let row = vec![Run("abc".into(), 0x1123456, 42, 17)];
        assert_eq!(paint(&row, 1, 1), "\x1b[0;1;7;38;2;18;52;86;48;5;42mb");
    }
}
