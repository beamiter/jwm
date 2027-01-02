//! A local, frozen search viewport. Only opaque history cursors leave the
//! viewer. A live update never moves a result under the user's eyes.
use super::review::MAX_ROWS;
use super::*;
use ui::{Tone, fit, style};

const MAX_QUERY: usize = 256;

// Keep editing, case handling, header clipping and quoting identical for
// historical rows, a single replay frame and replay-wide searches.
#[derive(Default)]
pub(super) struct Query {
    pub text: String,
    pub ignore_ascii_case: bool,
}

impl Query {
    pub(super) fn edit(&mut self, event: Event, message: &mut String) -> bool {
        match event {
            Event::Text(text)
                if self.text.len() + text.len() <= MAX_QUERY
                    && !text.chars().any(wire::unsafe_character) =>
            {
                self.text.push_str(&text)
            }
            Event::Text(_) | Event::Invalid => {
                *message = "只支持单行搜索，最多 256 字节".into();
                return false;
            }
            Event::Control('u') => self.text.clear(),
            Event::Key(Key::Tab) => self.ignore_ascii_case = !self.ignore_ascii_case,
            Event::Key(Key::Backspace) => {
                let Some((i, _)) = self.text.grapheme_indices(true).next_back() else {
                    return false;
                };
                self.text.truncate(i);
            }
            _ => return false,
        }
        true
    }

    // ASCII folding preserves byte offsets into the original UTF-8.
    pub(super) fn matcher(&self) -> impl FnMut(&str) -> Option<usize> + '_ {
        let folded = self
            .ignore_ascii_case
            .then(|| self.text.to_ascii_lowercase());
        let mut scratch = String::new();
        move |line| {
            if let Some(query) = &folded {
                scratch.clear();
                scratch.push_str(line);
                scratch.make_ascii_lowercase();
                scratch.find(query)
            } else {
                line.find(&self.text)
            }
        }
    }

    pub(super) fn header(&self, width: usize, label: &str, count: String) -> String {
        let count = if self.ignore_ascii_case && width >= 52 {
            format!("忽略大小写 · {count}")
        } else if self.ignore_ascii_case {
            format!("Aa·{count}")
        } else {
            count
        };
        let room = width.saturating_sub(7 + label.width() + count.width());
        let query = slice(&self.text, self.text.width().saturating_sub(room), room);
        chrome::bar(
            width,
            Tone::Focus,
            label,
            &format!("  {query}▏"),
            &format!(" {count} "),
        )
    }
}

pub(super) fn quote(
    line: Option<&str>,
    can_quote: bool,
    draft: &mut String,
    message: &mut String,
) -> bool {
    *message = if !can_quote {
        "只读成员不能起草提案"
    } else if !draft.is_empty() {
        "草稿不为空，已保留原稿"
    } else if let Some(line) = line {
        let line = line.trim_end();
        if line.is_empty() || line.len() + 2 > wire::MAX_INPUT_TEXT {
            "空行或超长行无法引用"
        } else {
            draft.push_str("> ");
            draft.push_str(line);
            return true;
        }
    } else {
        "请先查找要引用的行"
    }
    .into();
    false
}

#[derive(Default)]
pub(super) struct Search {
    // Newest first, so that loading an older page preserves result indices.
    rows: Vec<String>,
    cursor: String,
    query: Query,
    hits: Vec<(usize, usize)>,
    selected: usize,
    message: String,
    can_quote: bool,
    replay: bool,
}

impl Search {
    pub(super) fn new(frame: &wire::Frame, review: Option<&Review>, role: Role) -> Self {
        let (rows, cursor) = match review {
            Some(review) => (&review.rows, &review.cursor),
            None => (&frame.rows, &frame.history_cursor),
        };
        let mut search = Self {
            can_quote: role != Role::View,
            ..Self::default()
        };
        search.append(rows, cursor);
        search
    }

    // A replay contains only the captured grid. Never load a live history
    // page below a snapshot or transfer a past cursor to another frame.
    pub(super) fn replay(rows: &[impl AsRef<[Run]>], role: Role) -> Self {
        let mut search = Self {
            can_quote: role != Role::View,
            replay: true,
            ..Self::default()
        };
        search.append(rows, "");
        search
    }

    fn append(&mut self, rows: &[impl AsRef<[Run]>], cursor: &str) {
        let from = self.rows.len();
        self.rows
            .extend(rows.iter().rev().take(MAX_ROWS - from).map(|r| {
                r.as_ref()
                    .iter()
                    .map(|run| run.0.as_str())
                    .collect::<String>()
            }));
        self.cursor = cursor.into();
        self.match_rows(from);
    }

    fn match_rows(&mut self, start: usize) {
        if self.query.text.is_empty() {
            return;
        }
        // One result per physical row, even across a colour or cursor boundary.
        let mut matcher = self.query.matcher();
        for (row, line) in self.rows.iter().enumerate().skip(start) {
            if let Some(byte) = matcher(line) {
                self.hits.push((row, byte));
            }
        }
    }

    pub(super) fn quote(&mut self, draft: &mut String) -> bool {
        let line = self
            .hits
            .get(self.selected)
            .map(|&(i, _)| self.rows[i].as_str());
        quote(line, self.can_quote, draft, &mut self.message)
    }

    pub(super) fn older(&mut self, page: wire::HistoryPage) {
        let previous = self.hits.len();
        self.append(&page.rows, &page.cursor);
        if self.hits.len() > previous {
            self.selected = previous;
        } else {
            self.message = if self.query.text.is_empty() {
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
            Event::Key(key @ (Key::Home | Key::End)) => {
                self.selected = if matches!(key, Key::Home) {
                    self.hits.len().saturating_sub(1)
                } else {
                    0
                };
                return None;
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
            other => {
                if !self.query.edit(other, &mut self.message) {
                    return None;
                }
            }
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
        let count = if self.query.text.is_empty() {
            format!("{} 行", self.rows.len())
        } else if hit.is_none() {
            "无匹配".into()
        } else {
            format!("{}/{} 行", self.selected + 1, self.hits.len())
        };
        let label = if self.replay && width >= 32 {
            "回放搜索"
        } else {
            "搜索"
        };
        let mut lines = vec![self.query.header(width, label, count)];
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
            } else if self
                .hits
                .binary_search_by_key(&i, |&(line, _)| line)
                .is_ok()
            {
                Tone::Hint
            } else {
                Tone::Body
            };
            lines.push(style(tone, text));
        }
        if rows > 1 {
            lines.resize(rows - 1, String::new());
            let footer = if self.message.is_empty() {
                ui::hints(
                    width,
                    &[
                        "Esc 返回",
                        "↑↓ 匹配",
                        if self.can_quote && hit.is_some() {
                            "^Y 引用"
                        } else {
                            ""
                        },
                        if !self.cursor.is_empty() && self.rows.len() < MAX_ROWS {
                            "PgUp 更早"
                        } else {
                            ""
                        },
                        if width < 52 {
                            "Tab Aa"
                        } else if self.query.ignore_ascii_case {
                            "Tab 区分大小写"
                        } else {
                            "Tab 忽略大小写"
                        },
                        "^U 清空",
                        "本地搜索",
                    ],
                )
            } else {
                fit(&self.message, width)
            };
            lines.push(style(Tone::Bar, &footer));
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
        let mut s = Search::new(&frame, None, Role::View);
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
    fn search_quotes_the_original_text_only_into_an_empty_local_proposal() {
        let mut frame = state(Role::Edit).frame.unwrap();
        frame.rows[1] = vec![Run("部署 ERROR 甲".into(), 5, -1, 0)];
        frame.rows[2] = vec![Run("日志 Error 乙 ".into(), 5, -1, 0)];
        for role in [Role::View, Role::Propose, Role::Edit] {
            let mut s = Search::new(&frame, None, role);
            let mut draft = String::new();
            s.key(Event::Text("error".into()));
            assert!(!s.quote(&mut draft));
            s.key(Event::Key(Key::Tab));
            assert_eq!(s.hits.len(), 2);
            s.key(Event::Key(Key::Home));
            assert_eq!(s.selected, 1);
            s.key(Event::Key(Key::End));
            assert_eq!(s.selected, 0);
            assert_eq!(s.quote(&mut draft), role != Role::View);
            let expected = if role == Role::View {
                ""
            } else {
                "> 日志 Error 乙"
            };
            assert_eq!(draft, expected);
            s.key(Event::Key(Key::Up));
            assert!(!s.quote(&mut draft));
            assert_eq!(draft, expected);
            s.key(Event::Key(Key::Tab));
            assert!(s.hits.is_empty());
        }
    }

    #[test]
    fn search_is_bounded_even_with_paste_and_long_history() {
        let frame = state(Role::Edit).frame.unwrap();
        let mut s = Search::new(&frame, None, Role::View);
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
        assert!(s.query.text.is_empty());
        s.key(Event::Text("处理👩‍💻".into()));
        s.key(Event::Key(Key::Backspace));
        assert_eq!(s.query.text, "处理");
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
