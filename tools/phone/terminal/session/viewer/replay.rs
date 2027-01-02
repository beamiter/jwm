//! A short, per-connection rewind buffer for screens that scrollback cannot
//! recover (full-screen tools, progress bars, rewritten terminal lines).
//! Only retain the validated visible grid. No history cursors, authority,
//! inputs, proposals, labels or extra network round trips are needed.
use super::super::stream::Mapping;
use super::*;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use ui::Tone;

const MAX_FRAMES: usize = 256;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(120);

struct Snapshot {
    at: Instant,
    revision: String,
    alternate: bool,
    clipped: bool,
    history: usize,
    cols: usize,
    rows: Vec<Rc<[Run]>>,
}

impl Snapshot {
    // At insertion charge only fresh rows. At eviction reclaim only rows
    // whose last reference is going away. The stream mapping is one-to-one,
    // so a row can never occur twice within a single snapshot.
    fn unique_bytes(&self) -> usize {
        size_of::<Self>()
            + self.revision.capacity()
            + self.rows.capacity() * size_of::<Rc<[Run]>>()
            + self
                .rows
                .iter()
                .filter(|row| Rc::strong_count(row) == 1)
                .map(|row| {
                    2 * size_of::<usize>()
                        + size_of_val(row.as_ref())
                        + row.iter().map(|run| run.0.capacity()).sum::<usize>()
                })
                .sum::<usize>()
    }

    fn previous(&self, mapping: &Mapping, row: usize) -> Option<&Rc<[Run]>> {
        let old = mapping.previous_row(&self.revision, row)?;
        self.rows.get(old.checked_sub(self.history)?)
    }
}

// The replay range is pinned throughout this overlay. Keep compact row
// coordinates only, never another copy of the recording or extra Rc owners.
const _: () = assert!(MAX_FRAMES <= 256 && wire::MAX_ROWS <= 256);

#[derive(Clone, Copy)]
struct Location {
    frame: u8,
    row: u8,
}

impl Location {
    fn text(self, frames: &VecDeque<Snapshot>) -> Cow<'_, str> {
        let row = &frames[self.frame as usize].rows[self.row as usize];
        match row.as_ref() {
            [] => Cow::Borrowed(""),
            [run] => Cow::Borrowed(&run.0),
            runs => Cow::Owned(runs.iter().map(|r| r.0.as_str()).collect()),
        }
    }
}

#[derive(Clone, Copy)]
struct Hit {
    at: Location,
    byte: usize,
}

#[derive(Default)]
struct Finder {
    query: search::Query,
    candidates: Vec<Location>,
    hits: Vec<Hit>,
    selected: usize,
    can_quote: bool,
    message: String,
}

impl Finder {
    fn new(frames: &VecDeque<Snapshot>, role: Role) -> Self {
        // Count lines across just two adjacent screens. Collapse a row
        // through cursor/colour changes and scrolling while preserving two
        // identical lines in one frame, and a later reappearance after a gap.
        let mut newer = HashMap::<Cow<'_, str>, usize>::new();
        let mut current = HashMap::new();
        let mut candidates = Vec::new();
        for (frame, shot) in frames.iter().enumerate().rev() {
            if frames
                .get(frame + 1)
                .is_some_and(|s| s.alternate != shot.alternate)
            {
                newer.clear();
            }
            for row in (0..shot.rows.len()).rev() {
                let at = Location {
                    frame: frame as u8,
                    row: row as u8,
                };
                let text = at.text(frames);
                if text.is_empty() {
                    continue;
                }
                let seen = newer.get(&text).copied().unwrap_or(0);
                let occurrences = current.entry(text).or_default();
                *occurrences += 1;
                if *occurrences > seen {
                    candidates.push(at);
                }
            }
            std::mem::swap(&mut newer, &mut current);
            current.clear();
        }
        Self {
            candidates,
            can_quote: role != Role::View,
            ..Self::default()
        }
    }

    fn key(&mut self, frames: &VecDeque<Snapshot>, event: Event, height: usize) {
        self.message.clear();
        let last = self.hits.len().saturating_sub(1);
        let page = height.saturating_sub(2).max(1);
        self.selected = match event {
            Event::Key(Key::Up) => (self.selected + 1).min(last),
            Event::Key(Key::Down) => self.selected.saturating_sub(1),
            Event::Key(Key::PageUp) => (self.selected + page).min(last),
            Event::Key(Key::PageDown) => self.selected.saturating_sub(page),
            Event::Key(Key::Home) => last,
            Event::Key(Key::End) => 0,
            other => {
                let old_len = self.query.text.len();
                if !self.query.edit(other, &mut self.message) {
                    return;
                }
                if self.query.text.is_empty() {
                    self.hits.clear();
                } else {
                    let mut matcher = self.query.matcher();
                    let mut find =
                        |at: Location| matcher(&at.text(frames)).map(|byte| Hit { at, byte });
                    if old_len != 0 && self.query.text.len() > old_len {
                        // Appending can only narrow the previous result set.
                        self.hits.retain_mut(|hit| {
                            if let Some(next) = find(hit.at) {
                                *hit = next;
                                true
                            } else {
                                false
                            }
                        });
                    } else {
                        self.hits.clear();
                        self.hits
                            .extend(self.candidates.iter().copied().filter_map(find));
                    }
                }
                0
            }
        };
    }

    fn lines(
        &self,
        frames: &VecDeque<Snapshot>,
        cursor: &Cursor,
        (cols, rows): (usize, usize),
    ) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(2);
        let mut count = if self.query.text.is_empty() {
            format!("{} 帧", frames.len())
        } else if self.hits.is_empty() {
            "无匹配".into()
        } else {
            format!("{}/{}", self.selected + 1, self.hits.len())
        };
        if cursor.new_output && width >= 46 {
            count.push_str(" · 新输出");
        }
        let label = if width >= 32 {
            "跨帧搜索"
        } else {
            "跨帧"
        };
        let mut lines = vec![self.query.header(width, label, count)];
        if rows > 1 {
            let start = self
                .selected
                .saturating_sub(height / 2)
                .min(self.hits.len().saturating_sub(height));
            for i in (start..(start + height).min(self.hits.len())).rev() {
                let Hit { at, byte } = self.hits[i];
                let shot = &frames[at.frame as usize];
                let age = cursor.opened.duration_since(shot.at).as_secs_f32();
                let n = usize::from(at.frame) + 1;
                let row = usize::from(at.row) + 1;
                let screen = if shot.alternate {
                    "备用屏"
                } else {
                    "主屏"
                };
                let meta = match width {
                    0..=17 => String::new(),
                    18..=49 => format!("{n}:{row} "),
                    _ => format!("帧 {n} · 行 {row}  −{age:.2}s  {screen}  "),
                };
                let text = at.text(frames);
                let free = width.saturating_sub(meta.width() + 2);
                let left = text[..byte].width().saturating_sub(free / 4);
                let excerpt = slice(&text, left, free);
                let (mark, tone) = if i == self.selected {
                    ("›", Tone::Alert)
                } else {
                    (" ", Tone::Body)
                };
                lines.push(ui::style(
                    tone,
                    &ui::fit(&format!("{mark} {meta}{excerpt}"), width),
                ));
            }
            if self.hits.is_empty() && height > 0 {
                let hint = if self.query.text.is_empty() {
                    " 输入关键词检索全部回放帧，连续重复的行只列一次"
                } else {
                    " 未找到匹配行，Tab 切换英文大小写匹配"
                };
                lines.push(ui::style(Tone::Hint, &ui::fit(hint, width)));
            }
            lines.resize(rows - 1, String::new());
            let footer = if self.message.is_empty() {
                ui::hints(
                    width,
                    &[
                        "Enter 定位",
                        "Esc 返回",
                        "↑↓ 匹配",
                        if self.can_quote && !self.hits.is_empty() {
                            "^Y 引用"
                        } else {
                            ""
                        },
                        "Tab Aa",
                        "^U 清空",
                        "PgUp/PgDn 翻页",
                    ],
                )
            } else {
                ui::fit(&self.message, width)
            };
            lines.push(ui::style(Tone::Bar, &footer));
        }
        lines
    }
}

struct Cursor {
    finder: Option<Finder>,
    // Keep the cell position, independent of the window size at selection.
    landed: Option<(Location, usize)>,
    opened: Instant,
    index: usize,
    pan: Option<(usize, usize)>,
    new_output: bool,
}

#[derive(Default)]
pub(super) struct Replay {
    frames: VecDeque<Snapshot>,
    bytes: usize,
    cursor: Option<Cursor>,
}

impl Replay {
    pub(super) fn active(&self) -> bool {
        self.cursor.is_some()
    }

    pub(super) fn searching(&self) -> bool {
        self.cursor.as_ref().is_some_and(|c| c.finder.is_some())
    }

    pub(super) fn close(&mut self) {
        self.cursor = None;
    }

    pub(super) fn open(&mut self, frame: &wire::Frame, now: Instant) {
        self.observe(frame, None, now);
        self.cursor = Some(Cursor {
            finder: None,
            landed: None,
            opened: now,
            index: self.frames.len().saturating_sub(2),
            pan: None,
            new_output: false,
        });
    }

    // Polls still enforce revocation, expiry and input state while replaying.
    // Pin the entire range under inspection until exit. A changing host
    // should never move a frame or search hit out from under the viewer.
    pub(super) fn observe(
        &mut self,
        frame: &wire::Frame,
        mapping: Option<&Mapping>,
        now: Instant,
    ) -> bool {
        if let Some(cursor) = &mut self.cursor {
            return self
                .frames
                .back()
                .is_some_and(|last| last.revision != frame.revision)
                && !std::mem::replace(&mut cursor.new_output, true);
        }
        let last = self.frames.back();
        if last.is_none_or(|old| {
            old.revision != frame.revision || now.duration_since(old.at) >= MAX_AGE
        }) {
            let rows = frame.rows[frame.history..]
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    last.and_then(|old| old.previous(mapping?, frame.history + i))
                        .cloned()
                        .unwrap_or_else(|| Rc::from(row.as_slice()))
                })
                .collect();
            let shot = Snapshot {
                rows,
                at: now,
                revision: frame.revision.clone(),
                alternate: frame.alternate,
                clipped: frame.clipped,
                history: frame.history,
                cols: frame.cols,
            };
            self.bytes += shot.unique_bytes();
            self.frames.push_back(shot);
        }
        // One validated grid always fits. Keep the current screen even if
        // the connection has been idle for the entire capture window.
        while self.frames.len() > 1
            && (self.frames.len() > MAX_FRAMES
                || self.bytes > MAX_BYTES
                || now.duration_since(self.frames[0].at) >= MAX_AGE)
        {
            self.bytes -= self.frames.pop_front().unwrap().unique_bytes();
        }
        false
    }

    fn current(&self) -> &Snapshot {
        &self.frames[self.cursor.as_ref().unwrap().index]
    }

    fn viewport(&self, (cols, rows): (usize, usize)) -> (usize, usize) {
        let shot = self.current();
        let height = rows.saturating_sub(2);
        let cursor = self.cursor.as_ref().unwrap();
        let (top, left) = if let Some((at, column)) = cursor.landed {
            (
                usize::from(at.row).saturating_sub(height / 2),
                column.saturating_sub(cols / 4),
            )
        } else {
            cursor
                .pan
                .unwrap_or_else(|| mirror::viewport(&shot.rows, cols, height, shot.alternate))
        };
        (
            top.min(shot.rows.len().saturating_sub(height)),
            left.min(shot.cols.saturating_sub(cols)),
        )
    }

    fn navigate(&mut self, key: Key, size: (usize, usize)) {
        let cursor = self.cursor.as_mut().unwrap();
        let index = cursor.index;
        let next = match key {
            Key::Left => index.saturating_sub(1),
            Key::Right => index + 1,
            Key::PageUp => index.saturating_sub(10),
            Key::PageDown => index + 10,
            Key::Home => 0,
            Key::Up | Key::Down | Key::Tab | Key::BackTab => {
                let (top, left) = self.viewport(size);
                let cursor = self.cursor.as_mut().unwrap();
                cursor.landed = None;
                cursor.pan = Some(match key {
                    Key::Up => (top.saturating_sub(1), left),
                    Key::Down => (top + 1, left),
                    Key::Tab => (top, left + 8),
                    _ => (top, left.saturating_sub(8)),
                });
                return;
            }
            _ => return,
        };
        cursor.index = next.min(self.frames.len() - 1);
        if cursor.index != index {
            cursor.pan = None;
            cursor.landed = None;
        }
    }

    pub(super) fn lines(&self, size @ (cols, rows): (usize, usize)) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(2);
        let cursor = self.cursor.as_ref().unwrap();
        if let Some(finder) = &cursor.finder {
            return finder.lines(&self.frames, cursor, size);
        }
        let shot = self.current();
        let age = cursor.opened.duration_since(shot.at).as_secs_f32();
        let update = if cursor.new_output { "新输出  " } else { "" };
        let screen = if shot.alternate { "  备用屏" } else { "" };
        let crop = if shot.clipped { "  裁剪" } else { "" };
        let count = self.frames.len();
        let n = cursor.index + 1;
        let line = cursor.landed.map_or_else(String::new, |(at, column)| {
            format!(" · 行 {} 列 {}", usize::from(at.row) + 1, column + 1)
        });
        let text = format!(" {update}{n}/{count}{line}  −{age:.2}s{screen}{crop}");
        let mut lines = vec![chrome::bar(
            width,
            if cursor.new_output {
                Tone::Alert
            } else {
                Tone::Focus
            },
            "回放",
            &text,
            if width < 40 {
                " Esc "
            } else {
                " 本地只读   Esc 实时 "
            },
        )];
        if rows > 1 {
            let (top, left) = self.viewport(size);
            lines.extend(
                shot.rows
                    .iter()
                    .skip(top)
                    .take(height)
                    .enumerate()
                    .map(|(i, row)| {
                        if let Some((at, _)) = cursor.landed
                            && usize::from(at.row) == top + i
                        {
                            return ui::style(
                                Tone::Alert,
                                slice(&at.text(&self.frames), left, cols),
                            );
                        }
                        paint(row, left, cols)
                    }),
            );
            lines.resize(rows - 1, String::new());
            lines.push(ui::style(
                Tone::Bar,
                &ui::hints(
                    width,
                    &[
                        "←→ 逐帧",
                        "/ 搜全部帧",
                        "^F 搜本帧",
                        "↑↓ 逐行",
                        "PgUp/PgDn 跳十帧",
                        "Home 最早",
                        "Tab/Shift+Tab 平移",
                        "^U 清空",
                    ],
                ),
            ));
        }
        lines
    }
}

impl View {
    pub(super) fn replay_key(&mut self, state: &State, event: Event, size: (usize, usize)) {
        let cursor = self.replay.cursor.as_mut().unwrap();
        let frames = &self.replay.frames;
        if let Some(finder) = &mut cursor.finder {
            match event {
                Event::Control('q' | '}') => self.quit = true,
                Event::Control('c') | Event::Key(Key::Escape) => cursor.finder = None,
                Event::Key(Key::Enter) => {
                    if let Some(&hit) = finder.hits.get(finder.selected) {
                        cursor.index = usize::from(hit.at.frame);
                        cursor.pan = None;
                        let column = hit.at.text(frames)[..hit.byte].width();
                        cursor.landed = Some((hit.at, column));
                        cursor.finder = None;
                    }
                }
                Event::Control('y') => {
                    let line = finder.hits.get(finder.selected).map(|h| h.at.text(frames));
                    if search::quote(
                        line.as_deref(),
                        finder.can_quote,
                        &mut self.draft,
                        &mut finder.message,
                    ) {
                        self.show_board(None, false);
                        self.notice = "已引用到草稿，尚未发布".into();
                    }
                }
                other => finder.key(frames, other, size.1),
            }
            return;
        }
        match event {
            Event::Text(text) if text.starts_with('/') => {
                let mut finder = Finder::new(frames, state.role);
                finder.key(frames, Event::Text(text[1..].into()), size.1);
                cursor.finder = Some(finder);
            }
            Event::Control('q' | '}') => self.quit = true,
            Event::Control('n' | 'c') | Event::Key(Key::Escape | Key::End) => self.replay.close(),
            Event::Control('f') => {
                self.search = Some(search::Search::replay(
                    &self.replay.current().rows,
                    state.role,
                ));
            }
            Event::Control('u') => {
                self.replay = Replay::default();
                self.replay
                    .open(state.frame.as_ref().unwrap(), Instant::now());
            }
            Event::Key(key) => self.replay.navigate(key, size),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cells, state};
    use super::*;

    #[test]
    fn only_screen_changes_use_slots_and_capture_stays_bounded() {
        let now = Instant::now();
        let mut frame = state(Role::View).frame.unwrap();
        let mut replay = Replay::default();
        for version in 0..MAX_FRAMES + 5 {
            frame.revision = format!("{version:016x}");
            replay.observe(&frame, None, now);
            replay.observe(&frame, None, now);
            assert_eq!(replay.frames.len(), (version + 1).min(MAX_FRAMES));
        }
        assert_eq!(replay.frames[0].revision, "0000000000000005");
        frame.cols = 512;
        frame.rows = vec![vec![Run("x".repeat(512), 1, -1, 0)]; 120];
        assert!(frame.valid());
        for version in 0..160 {
            frame.revision = format!("{version:016x}");
            replay.observe(&frame, None, now);
            assert!(replay.bytes <= MAX_BYTES);
        }
        assert!(replay.frames.len() < 160);
        replay.open(&frame, now + MAX_AGE);
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.bytes, replay.current().unique_bytes());
    }

    #[test]
    fn delta_shares_visible_rows_and_evicts_their_storage_only_once() {
        use super::super::super::stream::{Poller, Update};
        use std::os::unix::net::UnixStream;
        let mut session = state(Role::View);
        let before = session.frame.as_mut().unwrap();
        before.history = 1;
        before.rows = ["hidden", "one", "two"]
            .map(|s| vec![Run(s.into(), 5, -1, 0)])
            .into();
        let mut replay = Replay::default();
        let now = Instant::now();
        replay.observe(before, None, now);
        let mut next = before.clone();
        next.history = 0;
        next.revision = "a".repeat(16);
        next.rows = vec![];
        let update = Update {
            id: session.id.clone(),
            base: before.revision.clone(),
            members: session.members.clone(),
            presence: None,
            focus: None,
            turn: session.turn,
            proposals: None,
            frame: Some(next),
            slots: vec![2, 0, 1],
        };
        let (reader, mut broker) = UnixStream::pair().unwrap();
        wire::send(&mut broker, &Response::Update(update), wire::MAX_REPLY).unwrap();
        let mut poller = Poller::default();
        let Response::State(updated) = poller
            .poll(&mut Client::Local(reader), &mut session)
            .unwrap()
        else {
            panic!()
        };
        let frame = updated.frame.unwrap();
        replay.observe(
            &frame,
            poller.mapping.as_ref(),
            now + Duration::from_secs(1),
        );
        let (a, b) = (&replay.frames[0].rows, &replay.frames[1].rows);
        assert_eq!(a.len(), 2);
        assert!(Rc::ptr_eq(&a[1], &b[0]) && Rc::ptr_eq(&a[0], &b[2]));
        assert_eq!(b[1][0].0, "hidden");
        replay.observe(&frame, None, now + MAX_AGE);
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.bytes, replay.frames[0].unique_bytes());
    }

    #[test]
    fn replay_pins_old_full_screen_and_search_never_fetches_live_history() {
        for role in [Role::View, Role::Edit] {
            let session = state(role);
            let mut view = View {
                screen: Screen::Mirror,
                ..View::default()
            };
            let now = Instant::now();
            let frame = session.frame.as_ref().unwrap();
            let mut old = frame.clone();
            old.alternate = true;
            old.history_cursor.clear();
            old.revision = "4".repeat(16);
            old.rows[1] = vec![Run("已消失".into(), 13, -1, 1)];
            view.replay.observe(&old, None, now);
            view.replay.open(frame, now + Duration::from_millis(100));
            assert!(view.overlay());
            let mut fresh = frame.clone();
            fresh.revision = "f".repeat(16);
            assert!(view.replay.observe(&fresh, None, now + MAX_AGE));
            assert!(!view.replay.observe(&fresh, None, now + MAX_AGE));
            let size = (80, 8);
            for event in [
                Event::Control('g'),
                Event::Control('t'),
                Event::Text("x".into()),
                Event::Key(Key::Enter),
            ] {
                view.replay_key(&session, event, size);
            }
            let lines = view.replay.lines(size).join("");
            for marker in ["回放", "−0.10s", "1/2", "备用屏", "新输出", "已消失"] {
                assert!(lines.contains(marker));
            }
            assert!(view.draft.is_empty());
            view.replay_key(&session, Event::Control('f'), size);
            let search = view.search.as_mut().unwrap();
            assert!(search.key(Event::Key(Key::PageUp)).is_none());
            assert!(search.key(Event::Text("消失".into())).is_none());
            assert_eq!(search.quote(&mut view.draft), role == Role::Edit);
            if role == Role::Edit {
                assert_eq!(view.draft, "> 已消失");
            }
            view.search = None;
            view.replay_key(&session, Event::Control('u'), size);
            assert!(view.replay.active());
            assert_eq!(view.replay.frames.len(), 1);
            assert!(!view.replay.lines(size).join("").contains("已消失"));
            view.reconnected(false);
            assert!(view.replay.frames.is_empty() && !view.overlay());
        }
    }

    #[test]
    fn frame_navigation_and_viewport_are_local_and_fit_small_windows() {
        let now = Instant::now();
        let mut frame = state(Role::Edit).frame.unwrap();
        let mut replay = Replay::default();
        for n in 0..14 {
            frame.revision = format!("{n:016x}");
            replay.observe(&frame, None, now);
        }
        replay.open(&frame, now);
        for (key, index) in [
            (Key::PageUp, 2),
            (Key::Left, 1),
            (Key::Right, 2),
            (Key::Home, 0),
            (Key::PageDown, 10),
            (Key::PageDown, 13),
            (Key::Right, 13),
        ] {
            replay.navigate(key, (20, 6));
            assert_eq!(replay.cursor.as_ref().unwrap().index, index);
        }
        for (key, position) in [
            (Key::Down, (1, 0)),
            (Key::Tab, (1, 8)),
            (Key::Up, (0, 8)),
            (Key::BackTab, (0, 0)),
        ] {
            replay.navigate(key, (20, 6));
            assert_eq!(replay.viewport((20, 6)), position);
        }
        for w in 1..96 {
            for h in 1..8 {
                let lines = replay.lines((w, h));
                assert_eq!(lines.len(), h);
                assert!(lines.iter().all(|l| cells(l) <= w));
            }
        }
    }

    #[test]
    fn search_counts_reappearances_but_collapses_repeated_scrolling_rows() {
        let now = Instant::now();
        let mut frame = state(Role::View).frame.unwrap();
        let mut replay = Replay::default();
        for (i, names) in [
            ["A", "A", "B"],
            ["C", "A", "A"],
            ["B", "C", "A"],
            ["A", "B", "C"],
            ["D", "B", "C"],
            ["D", "A", "C"],
            ["D", "A", "C"],
        ]
        .iter()
        .enumerate()
        {
            frame.revision = format!("{i:016x}");
            frame.history_cursor.clear();
            frame.alternate = i == 6;
            frame.rows = names
                .iter()
                .map(|name| {
                    if i % 2 == 0 {
                        vec![Run(format!("结果 {name}"), 5, -1, 0)]
                    } else {
                        vec![
                            Run("结果 ".into(), 5, -1, 0),
                            Run(name.to_string(), 3, -1, 16),
                        ]
                    }
                })
                .collect();
            replay.observe(&frame, None, now);
        }
        let mut finder = Finder::new(&replay.frames, Role::View);
        finder.key(&replay.frames, Event::Text("结果".into()), 4);
        let all = finder.hits.len();
        finder.key(&replay.frames, Event::Text(" a".into()), 4);
        assert!(finder.hits.is_empty());
        finder.key(&replay.frames, Event::Key(Key::Tab), 4);
        let positions: Vec<_> = finder.hits.iter().map(|h| (h.at.frame, h.at.row)).collect();
        assert_eq!(positions, [(6, 1), (5, 1), (3, 0), (1, 1)]);
        for (key, selected) in [
            (Key::Up, 1),
            (Key::Down, 0),
            (Key::PageUp, 2),
            (Key::PageDown, 0),
            (Key::Home, 3),
            (Key::End, 0),
        ] {
            finder.key(&replay.frames, Event::Key(key), 4);
            assert_eq!(finder.selected, selected);
        }
        finder.key(&replay.frames, Event::Key(Key::Backspace), 4);
        assert_eq!(finder.hits.len(), all);
        finder.key(&replay.frames, Event::Text("B".into()), 4);
        assert_eq!(finder.hits.len(), 2);
        finder.key(&replay.frames, Event::Control('u'), 4);
        assert!(finder.hits.is_empty());
        for text in ["line\nbreak".into(), "x".repeat(257), "\x1b[2J".into()] {
            finder.key(&replay.frames, Event::Text(text), 4);
            assert!(finder.query.text.is_empty() && !finder.message.is_empty());
        }
    }

    #[test]
    fn replay_search_jumps_to_the_original_row_and_recenters_across_resize() {
        let now = Instant::now();
        let session = state(Role::View);
        let mut view = View::default();
        let frame = session.frame.as_ref().unwrap();
        let mut old = frame.clone();
        old.revision = "a".repeat(16);
        old.alternate = true;
        old.history_cursor.clear();
        old.rows[23] = vec![
            Run(format!("{}跨", "宽".repeat(28)), 13, -1, 2),
            Run("行".into(), 3, -1, 16),
        ];
        view.replay.observe(&old, None, now);
        view.replay.open(frame, now);
        let size = (24, 6);
        for event in [
            Event::Key(Key::Right),
            Event::Key(Key::Tab),
            Event::Text("/跨行".into()),
        ] {
            view.replay_key(&session, event, size);
        }
        assert!(view.replay.searching());
        assert_eq!(view.replay.viewport(size), (0, 8));
        for w in 1..96 {
            for h in 1..7 {
                let lines = view.replay.lines((w, h));
                assert_eq!(lines.len(), h);
                assert!(lines.iter().all(|l| cells(l) <= w));
            }
        }
        view.replay_key(&session, Event::Key(Key::Escape), size);
        assert!(!view.replay.searching() && view.replay.active());
        assert_eq!(view.replay.viewport(size), (0, 8));
        assert_eq!(view.replay.current().revision, frame.revision);
        view.replay_key(&session, Event::Text("/跨行".into()), size);
        view.replay_key(&session, Event::Key(Key::Enter), size);
        assert!(!view.replay.searching() && view.replay.active());
        assert_eq!(view.replay.current().revision, old.revision);
        assert_eq!(view.replay.viewport(size), (21, 50));
        assert!(view.replay.lines((80, 8))[0].contains("行 24 列 57"));
        for size in [(9, 3), (45, 17), (160, 40)] {
            let lines = view.replay.lines(size);
            assert!(lines.join("").contains("跨行"));
            assert!(lines.iter().all(|l| cells(l) <= size.0));
        }
    }

    #[test]
    fn replay_search_quote_preserves_grants_and_drafts_and_never_arms_input() {
        for role in [Role::View, Role::Edit, Role::Propose] {
            let session = state(role);
            let mut view = View {
                screen: Screen::Mirror,
                draft: "未发送".into(),
                ..View::default()
            };
            view.replay
                .open(session.frame.as_ref().unwrap(), Instant::now());
            let send = |v: &mut View, e| v.replay_key(&session, e, (80, 8));
            send(&mut view, Event::Text("/主机".into()));
            for event in [
                Event::Control('t'),
                Event::Control('g'),
                Event::Control('y'),
            ] {
                send(&mut view, event);
            }
            assert!(view.replay.searching() && view.draft == "未发送");
            view.draft.clear();
            send(&mut view, Event::Control('y'));
            if role == Role::View {
                assert!(view.replay.searching() && view.draft.is_empty());
                assert!(view.replay.lines((80, 8)).join("").contains("只读成员"));
            } else {
                assert!(!view.overlay() && view.screen == Screen::MirrorBoard);
                assert_eq!(view.draft, "> 主机提示");
                assert!(view.mode == Mode::Proposal);
            }
        }
    }
}
