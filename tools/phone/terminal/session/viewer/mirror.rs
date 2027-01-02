//! A second view of a live PTY. The source remains in charge of sizing,
//! cursor/key encoding and drawing. Rebuild safe SGR from the masked grid.
use super::*;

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

    pub(super) fn mirror_lines(&self, state: &State, (width, rows): (usize, usize)) -> Vec<String> {
        let frame = state.frame.as_ref().unwrap();
        let screen = &frame.rows[frame.history..];
        let height = rows.saturating_sub(1);
        let cursor = screen.iter().enumerate().find_map(|(y, row)| {
            let mut x = 0;
            for Run(text, _, _, flags) in row {
                if flags & 16 != 0 {
                    return Some((x + text.width().max(1), y));
                }
                x += text.width();
            }
            None
        });
        // Preserve the host grid when it fits. On smaller terminals keep
        // the cursor in view without sending a resize or scroll to the host.
        let start = if screen.len() <= height {
            0
        } else if let Some((_, y)) = cursor {
            let bottom = if frame.alternate {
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
        let mut lines: Vec<_> = screen[start..]
            .iter()
            .take(height)
            .map(|r| paint(r, left, width))
            .collect();
        lines.resize(height, String::new());
        lines.insert(0, self.mirror_bar(state, width.saturating_sub(1)));
        lines
    }
}
