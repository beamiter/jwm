//! A second view of a live PTY. The source remains in charge of sizing,
//! cursor/key encoding and drawing. Rebuild safe SGR from the masked grid.
use super::super::stream::Mapping;
use super::*;

pub(super) struct Grid {
    pub revision: String,
    first: usize,
    left: usize,
}

pub(super) fn key_input(event: Event) -> Option<Input> {
    let key = match event {
        Event::Chord(input) => return Some(input),
        Event::Key(k) => k,
        Event::Control('a') => Key::CtrlA,
        Event::Control('c') => Key::CtrlC,
        Event::Control('d') => Key::CtrlD,
        Event::Control('e') => Key::CtrlE,
        Event::Control('k') => Key::CtrlK,
        Event::Control('l') => Key::CtrlL,
        Event::Control('r') => Key::CtrlR,
        Event::Control('u') => Key::CtrlU,
        Event::Control('w') => Key::CtrlW,
        Event::Control('z') => Key::CtrlZ,
        _ => return None,
    };
    Some(Input::Key { key })
}

impl View {
    pub(super) fn toggle_mirror(&mut self) {
        self.screen = match self.screen {
            Screen::Mirror => Screen::MirrorBoard,
            Screen::MirrorBoard => Screen::Mirror,
            Screen::Board => return,
        };
        self.review = None;
        self.details = false;
        self.mode = Mode::Proposal;
        self.notice.clear();
        self.left = 0;
    }

    pub(super) fn direct(&mut self, state: &State, event: Event) -> Option<Request> {
        let frame = state.frame.as_ref()?;
        if self.mode == Mode::Check {
            // After a conflict, do not let an already buffered Return submit
            // another writer's partial command. Ctrl+G opens the board.
            return None;
        }
        if self.protected {
            self.notice = "按键未发送 · ^O 查看输入设置".into();
            return None;
        }
        if taken(state) {
            self.notice = "按键未发送 · ^G 提案".into();
            return None;
        }
        if state.role != Role::Edit || !frame.writable {
            self.notice = "只读 · ^G 提案与回看".into();
            return None;
        }
        self.notice.clear();
        let input = match event {
            Event::Invalid => {
                self.mode = Mode::Check;
                self.notice = "输入未发送 · ^G 核对后继续".into();
                return None;
            }
            Event::Text(text) => {
                let input = Input::Text {
                    text,
                    submit: false,
                };
                if !input.valid() {
                    self.mode = Mode::Check;
                    self.notice = "粘贴未发送 · 仅支持单行，^G 打开提案".into();
                    return None;
                }
                input
            }
            other => {
                let Some(input) = key_input(other) else {
                    self.notice = "此按键未发送".into();
                    return None;
                };
                input
            }
        };
        Some(Request::Write {
            input,
            turn: state.turn,
            generation: frame.generation,
            alternate: frame.alternate,
        })
    }

    pub(super) fn mirror_lines(
        &self,
        state: &State,
        (width, rows): (usize, usize),
        previous: Option<(&Grid, &[String], &Mapping)>,
    ) -> (Grid, Vec<String>) {
        let frame = state.frame.as_ref().unwrap();
        let screen = &frame.rows[frame.history..];
        let height = rows.saturating_sub(1);
        let (start, left) = viewport(screen, width, height, frame.alternate);
        let grid = Grid {
            revision: frame.revision.clone(),
            first: frame.history + start,
            left,
        };
        let previous = previous.filter(|(old, _, _)| old.left == left);
        let mut lines: Vec<_> = screen[start..]
            .iter()
            .take(height)
            .enumerate()
            .map(|(i, r)| {
                if let Some((old, lines, mapping)) = previous
                    && let Some(src) = mapping.previous_row(&old.revision, grid.first + i)
                    && let Some(y) = src.checked_sub(old.first)
                    && let Some(line) = lines.get(y + 1)
                {
                    return line.clone();
                }
                paint(r, left, width)
            })
            .collect();
        lines.resize(height, String::new());
        lines.insert(0, self.mirror_bar(state, width.saturating_sub(1)));
        (grid, lines)
    }
}

/// Live and replayed screens follow the cursor using the same geometry.
pub(super) fn viewport(
    screen: &[impl AsRef<[Run]>],
    width: usize,
    height: usize,
    alternate: bool,
) -> (usize, usize) {
    let cursor = screen.iter().enumerate().find_map(|(y, row)| {
        // Only the cursor row needs Unicode cell widths for viewport selection.
        let row = row.as_ref();
        let i = row.iter().position(|run| run.3 & 16 != 0)?;
        let x: usize = row[..i].iter().map(|run| run.0.width()).sum();
        Some((x + row[i].0.width().max(1), y))
    });
    // Preserve the host grid when it fits. On smaller terminals keep
    // the cursor in view without sending a resize or scroll to the host.
    let start = if screen.len() <= height {
        0
    } else if let Some((_, y)) = cursor {
        let bottom = if alternate {
            screen.len()
        } else {
            live_end(screen, height)
        };
        bottom
            .saturating_sub(height)
            .min(y)
            .max((y + 1).saturating_sub(height))
    } else {
        live_end(screen, height).saturating_sub(height)
    };
    let left = cursor.map_or(0, |(end, _)| end.saturating_sub(width));
    (start, left)
}

/// Delete-lines at row two keeps the room header pinned. Only use it
/// for terminals advertising support for the usual full-screen controls.
pub(super) fn supports_scroll() -> bool {
    std::env::var("TERM").is_ok_and(|term| {
        matches!(
            term.split('-').next(),
            Some("xterm" | "screen" | "tmux" | "foot" | "rxvt" | "alacritty")
        )
    })
}

/// Use a matching painted row to propose an upward shift, then compare the
/// actual cost of both plans. Repeated lines can yield an imperfect guess,
/// so every other row (including cursor and colour changes) is still diffed.
pub(super) fn upward_shift(before: &[String], after: &[String]) -> usize {
    if after.len() < 4 || after.len() != before.len() {
        return 0;
    }
    let source = &before[1..];
    let body = &after[1..];
    let Some(i) = body
        .iter()
        .enumerate()
        .find_map(|(i, row)| (!row.is_empty() && *row != source[i]).then_some(i))
    else {
        return 0;
    };
    let Some(n) = source[i + 1..]
        .iter()
        .position(|row| row == &body[i])
        .map(|n| n + 1)
    else {
        return 0;
    };
    // Cost of the fixed cursor-position, erase and SGR reset around each
    // redrawn line. Keep the simpler plan on marginal savings.
    let cost = |shift| {
        body.iter()
            .enumerate()
            .filter(|(i, line)| source.get(i + shift) != Some(*line))
            .map(|(_, line)| line.len() + 14)
            .sum::<usize>()
    };
    if cost(n) + 32 < cost(0) { n } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shift_is_worthwhile_only_for_a_moving_body() {
        let grid = |rows: &str| rows.split(' ').map(str::to_string).collect::<Vec<_>>();
        let before = grid("title A B C D E F G H");
        assert_eq!(upward_shift(&before, &grid("head B C D E F G H I")), 1);
        assert_eq!(upward_shift(&before, &grid("head C D X F G H I J")), 2);
        assert_eq!(upward_shift(&before, &grid("head A B C D E F G I")), 0);
        assert_eq!(upward_shift(&before, &grid("head C B C D E F G H")), 0);
        assert_eq!(upward_shift(&before, &grid("head B C D E")), 0);
        assert_eq!(upward_shift(&[], &[]), 0);
    }
}
