//! A local, newest-first view of the current proposal board. Hold only an
//! ID, so a resolved proposal disappears from the preview on the next poll.
use super::{Event, Key, Role, State, chrome, ui, wrap};
use ui::{Tone, fit, style};

pub(super) struct Panel {
    id: Option<u64>,
    notice: String,
}

fn list_height(rows: usize) -> usize {
    let body = rows.saturating_sub(2);
    if body >= 6 {
        body - (body / 3).clamp(3, 8)
    } else {
        body
    }
}

impl Panel {
    pub(super) fn new(state: &State, selected: Option<u64>) -> Self {
        Self {
            id: selected.or_else(|| state.proposals.last().map(|p| p.id)),
            notice: String::new(),
        }
    }

    fn index(&self, state: &State) -> Option<usize> {
        let id = self.id?;
        state.proposals.iter().rev().position(|p| p.id == id)
    }

    pub(super) fn selected(&self, state: &State) -> Option<u64> {
        self.index(state)?;
        self.id
    }

    pub(super) fn notice(&mut self, text: &str) {
        self.notice = text.into();
    }

    pub(super) fn key(&mut self, state: &State, event: Event, (_, rows): (usize, usize)) {
        let Event::Key(key) = event else { return };
        let Some(last) = state.proposals.len().checked_sub(1) else {
            return;
        };
        let page = list_height(rows).max(1);
        let current = self.index(state);
        let index = match key {
            Key::Home => 0,
            Key::End => last,
            Key::Up => current.unwrap_or(0).saturating_sub(1),
            Key::Down => current.map_or(0, |i| (i + 1).min(last)),
            Key::PageUp => current.unwrap_or(0).saturating_sub(page),
            Key::PageDown => current.map_or(0, |i| (i + page).min(last)),
            _ => return,
        };
        self.id = Some(state.proposals[last - index].id);
        self.notice.clear();
    }

    pub(super) fn lines(&mut self, state: &State, (cols, rows): (usize, usize)) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let line = |tone, text: &str| style(tone, &fit(text, width));
        let count = state.proposals.len();
        // Follow the first arrival on a previously empty board. If a
        // selected ID was removed, only navigation may choose a new one.
        if self.id.is_none() {
            self.id = state.proposals.last().map(|p| p.id);
        }
        let index = self.index(state);
        let position = match index {
            Some(i) => format!("  {}/{}", i + 1, count),
            None => format!("  {count} 条"),
        };
        let title = if width >= 46 {
            format!("{position}   最新在前  ·  仅浏览")
        } else {
            position
        };
        let mut lines = vec![chrome::bar(
            width,
            Tone::Focus,
            "提案列表",
            &title,
            if width < 27 { " Esc " } else { " Esc 返回 " },
        )];
        let height = list_height(rows);
        let top = index
            .unwrap_or(0)
            .saturating_sub(height / 2)
            .min(count.saturating_sub(height));
        for (i, p) in state
            .proposals
            .iter()
            .rev()
            .enumerate()
            .skip(top)
            .take(height)
        {
            let selected = Some(i) == index;
            let marker = if selected { ">" } else { " " };
            let author = fit(&p.author, (width / 4).min(18));
            let time = if width >= 32 {
                format!("  @{}", p.turn)
            } else {
                String::new()
            };
            let summary = p.text.replace(['\n', '\t'], " ");
            let text = format!("{marker} #{}  {author}{time}  {}", p.id, summary.trim());
            lines.push(line(if selected { Tone::Focus } else { Tone::Body }, &text));
        }
        if count == 0 {
            lines.push(line(Tone::Strong, " 暂无提案"));
            let help = if state.role == Role::View {
                " 新提案会自动出现在这里"
            } else {
                " 可在提案板输入想法，按 Enter 发布"
            };
            lines.push(line(Tone::Body, help));
        } else if let Some(i) = index
            && lines.len() + 2 < rows
        {
            let p = &state.proposals[count - 1 - i];
            let title = format!(" 预览 #{}  ·  输入轮次 {}  ·  {}", p.id, p.turn, p.author);
            lines.push(line(Tone::Heading, &title));
            let available = rows - lines.len() - 1;
            for text in wrap(&p.text, width.max(1)).into_iter().take(available) {
                lines.push(fit(&text, width));
            }
        }
        lines.resize(rows, String::new());
        if rows > 1 {
            lines[rows - 1] = if count == 0 {
                line(Tone::Bar, " Esc 返回")
            } else if index.is_none() {
                line(Tone::Alert, " 提案已移除  ↑↓ 重新选择")
            } else if !self.notice.is_empty() {
                line(Tone::Alert, &self.notice)
            } else {
                style(
                    Tone::Bar,
                    &ui::hints(
                        width,
                        &[
                            "↑↓ 选择",
                            "Enter 详情",
                            if state.role == Role::View {
                                ""
                            } else {
                                "^Y 到空草稿"
                            },
                            "PgUp/PgDn 翻页",
                        ],
                    ),
                )
            };
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn selection_survives_new_arrivals_but_never_follows_a_deleted_row() {
        let mut s = state(Role::Edit);
        let mut p = Panel::new(&s, None);
        let mut newer = s.proposals[0].clone();
        newer.id = 9;
        newer.text = "另一条".into();
        s.proposals.push(newer);
        let lines = p.lines(&s, (80, 12));
        assert!(lines[1].contains("#9"));
        assert!(lines[2].contains("> #8"));
        assert!(lines[3].contains("预览 #8"));
        assert_eq!(p.selected(&s), Some(8));
        s.proposals.remove(0);
        let text = p.lines(&s, (80, 12)).join("");
        assert!(!text.contains("方案") && text.contains("已移除"));
        p.key(&s, Event::Key(Key::Enter), (80, 12));
        assert_eq!(p.selected(&s), None);
        p.key(&s, Event::Key(Key::Down), (80, 12));
        assert_eq!(p.selected(&s), Some(9));
    }

    #[test]
    fn empty_board_paging_and_read_only_hints() {
        let mut s = state(Role::View);
        let mut item = s.proposals.pop().unwrap();
        let mut p = Panel::new(&s, None);
        p.key(&s, Event::Key(Key::End), (40, 10));
        assert!(p.lines(&s, (40, 10)).join("").contains("暂无提案"));
        item.author = "开发者 👩‍💻".into();
        item.text = "两行\n宽字符\te\u{301}".into();
        for id in 1..=16 {
            item.id = id;
            s.proposals.push(item.clone());
        }
        assert!(!p.lines(&s, (80, 12)).join("").contains("^Y"));
        for (key, expected) in [
            (Key::PageDown, 11),
            (Key::End, 1),
            (Key::Down, 1),
            (Key::PageUp, 6),
            (Key::Home, 16),
            (Key::Up, 16),
        ] {
            p.key(&s, Event::Key(key), (40, 10));
            assert_eq!(p.selected(&s), Some(expected));
            assert!(
                p.lines(&s, (40, 10))
                    .join("")
                    .contains(&format!("> #{expected} "))
            );
        }
        for cols in 1..=80 {
            for rows in 1..=12 {
                let lines = p.lines(&s, (cols, rows));
                assert_eq!(lines.len(), rows);
                for line in lines {
                    assert!(!line.contains(['\n', '\t']));
                    let mut sgr = false;
                    let plain: String = line
                        .chars()
                        .filter(|&ch| {
                            if ch == '\x1b' {
                                sgr = true;
                            }
                            if sgr {
                                sgr = ch != 'm';
                                return false;
                            }
                            true
                        })
                        .collect();
                    assert!(plain.width() < cols);
                }
            }
        }
    }
}
