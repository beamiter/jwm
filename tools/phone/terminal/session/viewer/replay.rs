//! A short, per-connection rewind buffer for screens that scrollback cannot
//! recover (full-screen tools, progress bars, rewritten terminal lines).
//! Only retain the validated visible grid. No history cursors, authority,
//! inputs, proposals, labels or extra network round trips are needed.
use super::super::stream::Mapping;
use super::*;
use std::collections::VecDeque;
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

struct Cursor {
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

    pub(super) fn close(&mut self) {
        self.cursor = None;
    }

    pub(super) fn open(&mut self, frame: &wire::Frame, now: Instant) {
        self.observe(frame, None, now);
        self.cursor = Some(Cursor {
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
        let (top, left) = self
            .cursor
            .as_ref()
            .unwrap()
            .pan
            .unwrap_or_else(|| mirror::viewport(&shot.rows, cols, height, shot.alternate));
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
                self.cursor.as_mut().unwrap().pan = Some(match key {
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
        }
    }

    pub(super) fn lines(&self, size @ (cols, rows): (usize, usize)) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(2);
        let cursor = self.cursor.as_ref().unwrap();
        let shot = self.current();
        let age = cursor.opened.duration_since(shot.at).as_secs_f32();
        let update = if cursor.new_output { "新输出  " } else { "" };
        let screen = if shot.alternate { "  备用屏" } else { "" };
        let crop = if shot.clipped { "  裁剪" } else { "" };
        let count = self.frames.len();
        let n = cursor.index + 1;
        let text = format!(" {update}{n}/{count}  −{age:.2}s{screen}{crop}");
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
                    .map(|row| paint(row, left, cols)),
            );
            lines.resize(rows - 1, String::new());
            lines.push(ui::style(
                Tone::Bar,
                &ui::hints(
                    width,
                    &[
                        "←→ 逐帧",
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
        match event {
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
}
