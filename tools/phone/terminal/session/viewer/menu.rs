//! Owner-only menus. Use the same terminal decoder as the live view, but
//! mouse tracking is scoped to these pages and can never produce PTY input.
use super::*;
use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use std::sync::mpsc;
use ui::{Tone, fit, style};

// A short-lived menu precedes ordinary line prompts and potentially the
// relay host. Defer signals on this thread until after termios is restored,
// without installing process-wide handlers that would swallow a later ^C.
struct Mask(SigSet);

impl Mask {
    fn enter() -> RemoteResult<Self> {
        let mut set = SigSet::empty();
        for signal in [
            Signal::SIGHUP,
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGQUIT,
            Signal::SIGTSTP,
        ] {
            set.add(signal);
        }
        Ok(Self(set.thread_swap_mask(SigmaskHow::SIG_BLOCK)?))
    }

    fn interrupted(&self) -> bool {
        let mut pending = *SigSet::empty().as_ref();
        // SAFETY: pending is initialized by sigemptyset and we inspect
        // the resulting set only after sigpending succeeds.
        unsafe {
            libc::sigpending(&mut pending) != 0
                || SigSet::from_sigset_t_unchecked(pending)
                    .iter()
                    .any(|s| !self.0.contains(s))
        }
    }
}

impl Drop for Mask {
    fn drop(&mut self) {
        let _ = self.0.thread_set_mask();
    }
}

pub(super) struct Pointer {
    down: bool,
    x: usize,
    y: usize,
}

impl Pointer {
    pub(super) fn parse(packet: &[u8]) -> Option<Self> {
        let (&end, coords) = packet.strip_prefix(b"<0;")?.split_last()?;
        let (x, y) = std::str::from_utf8(coords).ok()?.split_once(';')?;
        Some(Self {
            down: match end {
                b'M' => true,
                b'm' => false,
                _ => return None,
            },
            x: x.parse().ok()?,
            y: y.parse().ok()?,
        })
    }
}

#[derive(PartialEq)]
struct Row {
    key: Option<char>,
    tone: Tone,
    label: String,
}

pub(crate) struct Menu {
    heading: &'static str,
    title: String,
    rows: Vec<Row>,
    update: Option<Box<dyn Fn() -> Menu + Send>>,
}

// A searchable menu owns the termios/keyboard state. Its caller owns the
// filtered rows, backing IDs and any background discovery. The callback
// may poll non-blockingly when the UI is idle.
type Refresh<'a> = dyn FnMut(Option<&str>, (usize, usize), bool) -> Option<Menu> + 'a;

pub(crate) const QUERY_MAX: usize = 256;

fn query_line(input: &str, width: usize) -> String {
    let room = width.saturating_sub(2);
    let cells = input.width();
    let text = slice(input, cells.saturating_sub(room), room);
    format!("{}▏", style(Tone::Strong, text))
}

impl Menu {
    pub(crate) fn new(heading: &'static str, title: String) -> Self {
        Self {
            heading,
            title,
            rows: Vec::new(),
            update: None,
        }
    }

    pub(crate) fn update_with(&mut self, update: impl Fn() -> Menu + Send + 'static) {
        self.update = Some(Box::new(update));
    }

    // A worker still running while the menu is in raw mode must inherit
    // the same signal mask, even when discovery started before page().
    pub(crate) fn background(name: &str, task: impl FnOnce() + Send + 'static) -> RemoteResult<()> {
        let _mask = Mask::enter()?;
        std::thread::Builder::new().name(name.into()).spawn(task)?;
        Ok(())
    }

    // Keep status I/O off the input thread. A slow broker must never trap
    // the user in a menu. Dropping the sender stops the refresh loop.
    fn watch(&mut self) -> Option<(mpsc::Sender<()>, mpsc::Receiver<Menu>)> {
        let update = self.update.take()?;
        let (stop, closed) = mpsc::channel();
        let (send, receive) = mpsc::sync_channel(1);
        Self::background("session-status", move || {
            while matches!(
                closed.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                if send.send(update()).is_err() {
                    break;
                }
            }
        })
        .ok()?;
        Some((stop, receive))
    }

    pub(crate) fn note(&mut self, tone: Tone, label: impl Into<String>) {
        self.rows.push(Row {
            key: None,
            tone,
            label: label.into(),
        });
    }

    pub(crate) fn choice(&mut self, key: char, tone: Tone, label: impl Into<String>) {
        self.rows.push(Row {
            key: Some(key),
            tone,
            label: label.into(),
        });
    }

    fn line(&self, row: &Row, selected: bool, width: usize) -> String {
        if let Some(key) = row.key {
            let name = fit(&row.label, width.saturating_sub(7));
            if selected {
                return chrome::bar(
                    width,
                    Tone::Live,
                    &format!("› {key}"),
                    &format!("  {name}"),
                    "",
                );
            }
            format!("  {}  {name}", ui::badge(row.tone, &key.to_string()))
        } else {
            style(row.tone, &fit(&row.label, width))
        }
    }

    pub(crate) fn fits(&self, (cols, rows): (usize, usize)) -> bool {
        cols >= 38 && rows >= self.rows.len() + 4
    }

    pub(crate) fn interactive() -> bool {
        io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && !std::env::var("TERM").is_ok_and(|t| t == "dumb")
    }

    pub(crate) fn choose(
        self,
        prompt: &str,
        ask: fn(&str) -> RemoteResult<String>,
    ) -> RemoteResult<String> {
        self.choose_with(prompt, ask, None)
    }

    pub(crate) fn choose_with(
        mut self,
        prompt: &str,
        ask: fn(&str) -> RemoteResult<String>,
        update: Option<&mut Refresh<'_>>,
    ) -> RemoteResult<String> {
        if Self::interactive()
            && self.fits(ui::size())
            && let Some(result) = self.page(prompt, update)?
        {
            return Ok(result);
        }
        // Tiny terminals, dumb terminals and redirected input retain a
        // line-oriented menu with identical numbers and confirmations.
        let width = ui::size().0.saturating_sub(1);
        println!("\n{}  {}", ui::badge(Tone::Live, self.heading), self.title);
        for row in &self.rows {
            println!("{}", self.line(row, false, width.max(38)));
        }
        ask(prompt)
    }

    fn page(
        &mut self,
        prompt: &str,
        mut update: Option<&mut Refresh<'_>>,
    ) -> RemoteResult<Option<String>> {
        let mask = Mask::enter()?;
        let mut tty = Tty::enter()?;
        let watch = self.watch();
        tty.mouse = true;
        let mut keyboard = Keyboard {
            mouse: true,
            ..Keyboard::default()
        };
        let mut keys = Vec::new();
        let mut selected: Option<usize> = None;
        let mut pressed = None;
        let mut input = String::new();
        let mut old = (0, 0);
        let mut refresh = true;
        while !mask.interrupted() {
            if let Some((_, updates)) = &watch
                && let Ok(next) = updates.try_recv()
                && (self.rows != next.rows
                    || self.heading != next.heading
                    || self.title != next.title)
            {
                // A seal or publication change can add or remove actions.
                // Reflow only at rest. Presence-only changes keep their keys
                // and can refresh while the user is typing an app name.
                let same_keys = self
                    .rows
                    .iter()
                    .map(|r| r.key)
                    .eq(next.rows.iter().map(|r| r.key));
                if same_keys
                    || (selected.is_none()
                        && pressed.is_none()
                        && input.is_empty()
                        && keyboard.bytes.is_empty())
                {
                    if !same_keys {
                        old = (0, 0);
                    }
                    *self = next;
                    refresh = true;
                }
            }
            let size = ui::size();
            let query = input.strip_prefix('/').filter(|_| update.is_some());
            // A background response must never move a pressed button,
            // reinterpret a typed number or remap a keyboard selection.
            if selected.is_none()
                && pressed.is_none()
                && (input.is_empty() || query.is_some())
                && keyboard.bytes.is_empty()
                && let Some(draw) = &mut update
                && let Some(next) = draw(query, size, refresh || size != old)
            {
                if self.rows.len() != next.rows.len() {
                    old = (0, 0);
                }
                *self = next;
                refresh = true;
            }
            if !self.fits(size) {
                return Ok(None);
            }
            let width = size.0.saturating_sub(5).min(88);
            let left = (size.0 - width) / 2 + 1;
            let top = ((size.1 - self.rows.len() - 3) / 2).min(3) + 1;
            if old != size {
                pressed = None;
                refresh = true;
            }
            if refresh {
                keys.clear();
                keys.extend(
                    self.rows
                        .iter()
                        .enumerate()
                        .filter_map(|(i, row)| row.key.map(|_| i)),
                );
                let mut out = String::new();
                if old == (0, 0) {
                    out.push_str("\x1b[?1006h\x1b[?1000h");
                }
                if size != old {
                    out.push_str("\x1b[2J");
                }
                old = size;
                let mut draw = |y, text| {
                    let _ = write!(out, "\x1b[{y};{left}H\x1b[K{text}");
                };
                draw(
                    top,
                    chrome::bar(
                        width,
                        Tone::Live,
                        self.heading,
                        &format!("  {}", self.title),
                        "",
                    ),
                );
                for (i, row) in self.rows.iter().enumerate() {
                    let active = selected.is_some_and(|s| keys[s] == i);
                    draw(top + 1 + i, self.line(row, active, width));
                }
                let y = top + self.rows.len() + 1;
                draw(
                    y,
                    style(
                        Tone::Heading,
                        &fit(
                            if query.is_some() {
                                "Enter 筛选  ·  Esc 取消  ·  ^U 清空"
                            } else {
                                "↑↓ 选择  ·  Enter 确认  ·  点击操作  ·  Esc 返回"
                            },
                            width,
                        ),
                    ),
                );
                let room = width.saturating_sub(input.width() + 2);
                let entry = if query.is_some() {
                    query_line(&input, width)
                } else if selected.is_some() {
                    String::new()
                } else {
                    format!("{} {}▏", fit(prompt, room), style(Tone::Strong, &input))
                };
                draw(y + 1, entry);
                let mut stdout = io::stdout().lock();
                stdout.write_all(out.as_bytes())?;
                stdout.flush()?;
                refresh = false;
            }
            let escape = keyboard.bytes == b"\x1b";
            if let Err(e) = tty.read(&mut keyboard.bytes, if escape { 35 } else { 150 }) {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if escape && keyboard.bytes == b"\x1b" {
                if query.is_some() {
                    keyboard.bytes.clear();
                    input.clear();
                    refresh = true;
                    continue;
                }
                break;
            }
            while let Some(event) = keyboard.next() {
                refresh = true;
                if update.is_some() && input.starts_with('/') {
                    match event {
                        Event::Control('c') | Event::Key(Key::Escape) => input.clear(),
                        Event::Control('q' | 'd') => return Ok(Some(String::new())),
                        Event::Key(Key::Enter) | Event::Control('j') => return Ok(Some(input)),
                        Event::Key(Key::Backspace) => {
                            if let Some((i, _)) = input[1..].grapheme_indices(true).next_back() {
                                input.truncate(i + 1);
                            } else {
                                input.clear();
                            }
                        }
                        Event::Control('u') => input.truncate(1),
                        Event::Text(s)
                            if input.len() + s.len() <= QUERY_MAX + 1
                                && !s.chars().any(wire::unsafe_character) =>
                        {
                            input.push_str(&s)
                        }
                        _ => {}
                    }
                    // Cancellation restores the committed result set on the
                    // next draw. A number in the same read belongs to neither.
                    if input.is_empty() {
                        keyboard.bytes.clear();
                    }
                    continue;
                }
                match event {
                    Event::Control('c' | 'q' | 'd') | Event::Key(Key::Escape) => {
                        return Ok(Some(String::new()));
                    }
                    Event::Control('f') if update.is_some() => {
                        selected = None;
                        input = "/".into();
                    }
                    Event::Key(k @ (Key::PageUp | Key::PageDown)) if update.is_some() => {
                        return Ok(Some(
                            if matches!(k, Key::PageUp) { "b" } else { "n" }.into(),
                        ));
                    }
                    Event::Text(s)
                        if update.is_some()
                            && input.is_empty()
                            && s.starts_with('/')
                            && s.len() <= QUERY_MAX + 1
                            && !s.chars().any(wire::unsafe_character) =>
                    {
                        selected = None;
                        input = s;
                    }
                    Event::Key(Key::Enter) | Event::Control('j')
                        if update.is_some()
                            && selected.is_some_and(|s| self.rows[keys[s]].key == Some('/')) =>
                    {
                        selected = None;
                        input = "/".into();
                    }
                    Event::Key(Key::Enter) | Event::Control('j') => {
                        return Ok(Some(
                            selected
                                .and_then(|s| self.rows[keys[s]].key)
                                .map_or_else(|| input.trim().to_owned(), |k| k.to_string()),
                        ));
                    }
                    Event::Key(key @ (Key::Up | Key::Down | Key::Tab | Key::BackTab))
                        if !keys.is_empty() =>
                    {
                        let n = keys.len();
                        selected = Some(if matches!(key, Key::Up | Key::BackTab) {
                            (selected.unwrap_or(0) + n - 1) % n
                        } else {
                            selected.map_or(0, |i| (i + 1) % n)
                        });
                        input.clear();
                    }
                    Event::Pointer(p) => {
                        let hit = keys.iter().position(|&i| {
                            p.y == top + 1 + i && (left..left + width).contains(&p.x)
                        });
                        if p.down {
                            selected = hit;
                            pressed = hit;
                            input.clear();
                            continue;
                        }
                        if let Some(i) = pressed.take()
                            && Some(i) == hit
                        {
                            let key = self.rows[keys[i]].key.unwrap();
                            if update.is_some() && key == '/' {
                                input = "/".into();
                            } else {
                                return Ok(Some(key.to_string()));
                            }
                        }
                        selected = None;
                    }
                    Event::Key(Key::Backspace) => {
                        selected = None;
                        input.pop();
                    }
                    Event::Control('u') => {
                        selected = None;
                        input.clear();
                    }
                    Event::Text(s)
                        if (s.len() + input.len()) <= 31
                            && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ') =>
                    {
                        selected = None;
                        input.push_str(&s);
                    }
                    _ => {
                        selected = None;
                        input.clear();
                    }
                }
                pressed = None;
            }
        }
        Ok(Some(String::new()))
    }
}
