//! A local, frozen search viewport. Only opaque history cursors leave the
//! viewer. A live update never moves a result under the user's eyes.
use super::*;
use ui::{Tone, fit, style};

const MAX_QUERY: usize = 256;
const MAX_ROWS: usize = 1024;

#[derive(Default)]
pub(super) struct Search {
    // Newest first, so that loading an older page preserves result indices.
    rows: Vec<String>,
    cursor: String,
    query: String,
    hits: Vec<(usize, usize)>,
    selected: usize,
    message: String,
}

impl Search {
    pub(super) fn new(frame: &wire::Frame, review: Option<&Review>) -> Self {
        let (rows, cursor) = match review {
            Some(review) => (&review.rows, &review.cursor),
            None => (&frame.rows, &frame.history_cursor),
        };
        let mut search = Self::default();
        search.append(rows, cursor);
        search
    }

    fn append(&mut self, rows: &[Vec<Run>], cursor: &str) {
        let from = self.rows.len();
        self.rows.extend(
            rows.iter()
                .rev()
                .take(MAX_ROWS - from)
                .map(|r| r.iter().map(|run| run.0.as_str()).collect::<String>()),
        );
        self.cursor = cursor.into();
        self.match_rows(from);
    }

    fn match_rows(&mut self, start: usize) {
        if self.query.is_empty() {
            return;
        }
        // One result per physical row, even across a colour or cursor boundary.
        for (row, line) in self.rows.iter().enumerate().skip(start) {
            if let Some(byte) = line.find(&self.query) {
                self.hits.push((row, byte));
            }
        }
    }

    pub(super) fn older(&mut self, page: wire::HistoryPage) {
        let previous = self.hits.len();
        self.append(&page.rows, &page.cursor);
        if self.hits.len() > previous {
            self.selected = previous;
        } else {
            self.message = if self.query.is_empty() {
                "已载入更早的历史"
            } else {
                "已载入 · 本页无匹配"
            }
            .into();
        }
    }

    pub(super) fn error(&mut self, message: String) {
        self.message = message;
    }

    pub(super) fn key(&mut self, event: Event) -> Option<Request> {
        self.message.clear();
        match event {
            Event::Text(text)
                if self.query.len() + text.len() <= MAX_QUERY
                    && !text.chars().any(wire::unsafe_character) =>
            {
                self.query.push_str(&text)
            }
            Event::Text(_) | Event::Invalid => {
                self.message = "只支持单行搜索，最多 256 字节".into();
                return None;
            }
            Event::Control('u') => self.query.clear(),
            Event::Key(Key::Backspace) => {
                let (i, _) = self.query.grapheme_indices(true).next_back()?;
                self.query.truncate(i);
            }
            Event::Key(key @ (Key::Enter | Key::Up | Key::Down)) => {
                let n = self.hits.len();
                if n != 0 {
                    self.selected =
                        (self.selected + if matches!(key, Key::Down) { n - 1 } else { 1 }) % n;
                }
                return None;
            }
            Event::Key(Key::PageUp) if self.rows.len() < MAX_ROWS && !self.cursor.is_empty() => {
                return Some(Request::History {
                    cursor: self.cursor.clone(),
                });
            }
            Event::Key(Key::PageUp) => {
                self.message = if self.rows.len() == MAX_ROWS {
                    "已达 1024 行上限"
                } else {
                    "没有更早的历史"
                }
                .into();
                return None;
            }
            _ => return None,
        }
        self.selected = 0;
        self.hits.clear();
        self.match_rows(0);
        None
    }

    pub(super) fn lines(&self, (cols, rows): (usize, usize)) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(2);
        let hit = self.hits.get(self.selected).copied();
        let count = if self.query.is_empty() {
            format!("{} 行", self.rows.len())
        } else if hit.is_none() {
            "无匹配".into()
        } else {
            format!("{}/{} 行", self.selected + 1, self.hits.len())
        };
        let room = width.saturating_sub(11 + count.width());
        let query = slice(&self.query, self.query.width().saturating_sub(room), room);
        let mut lines = vec![chrome::bar(
            width,
            Tone::Focus,
            "搜索",
            &format!("  {query}▏"),
            &format!(" {count} "),
        )];
        let (row, byte) = hit.unwrap_or_else(|| {
            let recent = self
                .rows
                .iter()
                .position(|line| !line.trim().is_empty())
                .unwrap_or(0);
            (recent, 0)
        });
        let base = row
            .saturating_sub(height / 2)
            .min(self.rows.len().saturating_sub(height));
        let left = self.rows[row][..byte].width().saturating_sub(width / 4);
        for i in (base..(base + height).min(self.rows.len())).rev() {
            let text = slice(&self.rows[i], left, width);
            // Highlight a whole matching row so combining sequences stay intact.
            let tone = if i == row && hit.is_some() {
                Tone::Alert
            } else if !self.query.is_empty() && text.contains(&self.query) {
                Tone::Hint
            } else {
                Tone::Body
            };
            lines.push(style(tone, text));
        }
        if rows > 1 {
            lines.resize(rows - 1, String::new());
            let footer = if !self.message.is_empty() {
                self.message.as_str()
            } else if !self.cursor.is_empty() && self.rows.len() < MAX_ROWS {
                if width < 60 {
                    " Esc 返回  ↑↓ 匹配  PgUp 更早"
                } else {
                    " Esc 返回  ↑↓ 匹配  PgUp 更早  ^U 清空  ·  仅在本地搜索"
                }
            } else if width < 48 {
                " Esc 返回  ↑↓ 匹配  ^U 清空"
            } else {
                " Esc 返回  ↑↓ 匹配  ^U 清空  ·  仅在本地搜索"
            };
            lines.push(style(Tone::Bar, &fit(footer, width)));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;

    #[test]
    fn search_across_runs_keeps_a_frozen_view_and_only_requests_history() {
        let mut frame = state(Role::View).frame.unwrap();
        frame.rows[1] = vec![
            Run("跟踪 · 进".into(), 5, -1, 0),
            Run("度".into(), 3, -1, 16),
        ];
        frame.rows[17] = vec![Run("新进度".into(), -1, -1, 0)];
        let mut s = Search::new(&frame, None);
        frame.rows.clear();
        assert!(s.key(Event::Text("进度".into())).is_none());
        assert_eq!(s.hits.len(), 2);
        assert!(s.lines((30, 5))[2].contains("新进度"));
        assert!(s.key(Event::Key(Key::Enter)).is_none());
        assert!(s.lines((30, 5)).join("").contains("跟踪 · 进度"));
        assert!(
            matches!(s.key(Event::Key(Key::PageUp)), Some(Request::History {cursor}) if cursor == "older")
        );
        s.older(wire::HistoryPage {
            rows: vec![vec![Run(format!("{}旧进度", "甲".repeat(90)), 3, 5, 0)]],
            cols: 200,
            cursor: String::new(),
            clipped: false,
        });
        assert!(s.lines((30, 5)).join("").contains("旧进度"));
        assert_eq!(s.selected, 2);
        assert!(s.key(Event::Key(Key::PageUp)).is_none());
        assert!(s.key(Event::Key(Key::Up)).is_none());
        assert_eq!(s.selected, 0);
        assert!(s.key(Event::Key(Key::Down)).is_none());
        assert_eq!(s.selected, 2);
        assert!(s.key(Event::Control('u')).is_none());
        assert!(s.hits.is_empty());
    }

    #[test]
    fn search_is_bounded_even_with_paste_and_long_history() {
        let frame = state(Role::Edit).frame.unwrap();
        let mut s = Search::new(&frame, None);
        for event in [
            Event::Text("多\n行".into()),
            Event::Text("x".repeat(257)),
            Event::Text("a\x1b[2J".into()),
            Event::Control('t'),
            Event::Control('g'),
            Event::Control('r'),
            Event::Key(Key::Enter),
        ] {
            assert!(s.key(event).is_none());
        }
        assert!(s.query.is_empty());
        s.key(Event::Text("处理👩‍💻".into()));
        s.key(Event::Key(Key::Backspace));
        assert_eq!(s.query, "处理");
        for _ in 0..15 {
            s.append(
                &vec![vec![Run("处理".into(), -1, -1, 0)]; wire::PAGE_ROWS],
                "next",
            );
        }
        assert_eq!(s.rows.len(), MAX_ROWS);
        assert!(s.key(Event::Key(Key::PageUp)).is_none());
        for rows in 1..=12 {
            for cols in 1..=80 {
                assert_eq!(s.lines((cols, rows)).len(), rows);
            }
        }
    }
}
