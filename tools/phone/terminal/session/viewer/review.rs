//! A local, bounded copy of the output. Live polls still enforce room
//! lifetime and permissions. Only explicit history requests leave this view.
use super::*;
use ui::{Tone, fit, style};

pub(super) const MAX_ROWS: usize = 1024;

pub(super) struct Review {
    pub rows: Vec<Vec<Run>>,
    pub cursor: String,
    pub offset: usize,
    pub full: bool,
    pub new_output: bool,
    cols: usize,
    advance: usize,
}

impl Review {
    fn new(frame: &wire::Frame, full: bool) -> Self {
        // Keep the last meaningful row as the bottom anchor. An almost
        // empty shell shouldn't require paging through its trailing blanks.
        let end = frame
            .rows
            .iter()
            .rposition(|row| {
                row.iter()
                    .any(|r| !r.0.trim().is_empty() || r.2 >= 0 || r.3 != 0)
            })
            .map_or(1, |i| i + 1);
        Self {
            rows: frame.rows[..end].to_vec(),
            cursor: frame.history_cursor.clone(),
            offset: 0,
            full,
            new_output: false,
            cols: frame.cols,
            advance: 0,
        }
    }

    fn up(&mut self, amount: usize, height: usize, notice: &mut String) -> Option<Request> {
        let max = self.rows.len().saturating_sub(height);
        if self.offset < max {
            self.offset = (self.offset + amount).min(max);
        } else if self.rows.len() == MAX_ROWS {
            *notice = "已达 1024 行上限".into();
        } else if self.cursor.is_empty() {
            *notice = "没有更早的历史".into();
        } else {
            self.advance = amount;
            return Some(Request::History {
                cursor: self.cursor.clone(),
            });
        }
        None
    }

    pub(super) fn older(&mut self, mut page: wire::HistoryPage, height: usize) {
        // Keep the newest part of a partial page, adjacent to the rows
        // already loaded. Never splice across a missing span of history.
        let available = MAX_ROWS - self.rows.len();
        let discard = page.rows.len().saturating_sub(available);
        page.rows.drain(..discard);
        self.cols = self.cols.max(page.cols);
        page.rows.append(&mut self.rows);
        self.rows = page.rows;
        self.offset = (self.offset + self.advance).min(self.rows.len().saturating_sub(height));
        self.cursor = if self.rows.len() < MAX_ROWS {
            page.cursor
        } else {
            String::new()
        };
    }

    pub(super) fn lines(
        &self,
        (cols, rows): (usize, usize),
        left: usize,
        notice: &str,
    ) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let height = rows.saturating_sub(2);
        let end = self
            .rows
            .len()
            .saturating_sub(self.offset.min(self.rows.len().saturating_sub(height)));
        let start = end.saturating_sub(height);
        let change = if self.new_output { "新输出  " } else { "" };
        let text = if height == 0 {
            format!("  {change}{} 行", self.rows.len())
        } else {
            format!("  {change}{}–{end}/{} 行", start + 1, self.rows.len())
        };
        let mut lines = vec![chrome::bar(
            width,
            if self.new_output {
                Tone::Alert
            } else {
                Tone::Focus
            },
            "回看",
            &text,
            if width < 40 {
                " Esc "
            } else {
                " 本地只读   End 实时 "
            },
        )];
        if rows > 1 {
            lines.extend(self.rows[start..end].iter().map(|r| paint(r, left, width)));
            lines.resize(rows - 1, String::new());
            let footer = if !notice.is_empty() {
                fit(notice, width)
            } else {
                ui::hints(
                    width,
                    &[
                        "↑↓ 逐行",
                        if width < 52 {
                            "PgUp 更早"
                        } else {
                            "PgUp/PgDn 翻页"
                        },
                        "^F 搜索",
                        "Esc 返回",
                        "←→ 平移",
                        "Home 最早",
                    ],
                )
            };
            lines.push(style(Tone::Bar, &footer));
        }
        lines
    }
}

impl View {
    pub(super) fn frozen(&self) -> bool {
        self.review.as_ref().is_some_and(|r| r.full)
    }

    pub(super) fn freeze(&mut self, frame: &wire::Frame) {
        self.disarm();
        self.details = false;
        self.review
            .get_or_insert_with(|| Review::new(frame, true))
            .full = true;
    }

    pub(super) fn review_key(
        &mut self,
        frame: &wire::Frame,
        key: Key,
        height: usize,
    ) -> Option<Request> {
        self.notice.clear();
        let review = self.review.get_or_insert_with(|| Review::new(frame, false));
        let height = height.max(1);
        let max = review.rows.len().saturating_sub(height);
        review.offset = review.offset.min(max);
        match key {
            Key::PageUp => return review.up(height, height, &mut self.notice),
            Key::Up => return review.up(1, height, &mut self.notice),
            Key::Home => review.offset = max,
            Key::Left => self.left = self.left.saturating_sub(8),
            Key::Right => self.left = (self.left + 8).min(review.cols.saturating_sub(1)),
            Key::Down => review.offset = review.offset.saturating_sub(1),
            Key::PageDown => {
                review.offset = review.offset.saturating_sub(height);
                if review.offset == 0 && !review.full {
                    self.review = None;
                }
            }
            Key::End | Key::Escape => {
                self.review = None;
                self.left = 0;
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;

    #[test]
    fn history_stops_at_capacity_and_keeps_adjacent_rows() {
        let frame = state(Role::View).frame.unwrap();
        let mut r = Review::new(&frame, true);
        r.rows.resize(MAX_ROWS - 1, vec![]);
        r.offset = MAX_ROWS - 11;
        let mut msg = String::new();
        assert!(matches!(
            r.up(1, 10, &mut msg),
            Some(Request::History { .. })
        ));
        r.older(
            wire::HistoryPage {
                rows: (0..wire::PAGE_ROWS)
                    .map(|i| vec![Run(i.to_string(), -1, -1, 0)])
                    .collect(),
                cols: 120,
                cursor: "older".into(),
                clipped: false,
            },
            10,
        );
        assert_eq!(r.rows.len(), MAX_ROWS);
        assert_eq!(r.rows[0][0].0, (wire::PAGE_ROWS - 1).to_string());
        assert_eq!(r.offset, MAX_ROWS - 10);
        assert!(r.cursor.is_empty() && r.up(10, 10, &mut msg).is_none());
        assert!(msg.contains("1024"));
    }

    #[test]
    fn frozen_screen_keeps_draft_skips_trailing_blanks_and_never_arms_input() {
        let frame = state(Role::Edit).frame.unwrap();
        let mut v = View {
            mode: Mode::Submit,
            draft: "未发送".into(),
            ..View::default()
        };
        v.freeze(&frame);
        assert!(v.mode == Mode::Proposal);
        assert_eq!(v.review.as_ref().unwrap().rows.len(), 2);
        for k in [Key::Home, Key::Down, Key::Up, Key::PageDown] {
            assert!(v.review_key(&frame, k, 1).is_none());
        }
        assert!(v.frozen() && v.draft == "未发送");
        let r = v.review.as_mut().unwrap();
        r.new_output = true;
        assert!(r.lines((40, 10), 0, "").join("").contains("新输出"));
        for h in 1..16 {
            for w in 1..80 {
                assert_eq!(r.lines((w, h), 0, "").len(), h);
            }
        }
        v.review_key(&frame, Key::End, 1);
        assert!(v.review.is_none());
    }
}
