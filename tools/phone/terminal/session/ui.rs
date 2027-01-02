//! Terminal chrome shared by the picker, owner status and guest views.
//! Only application-owned UI is styled here. The PTY keeps its own palette.
use super::{Role, wire::App};
use std::io::{self, IsTerminal};
use unicode_width::UnicodeWidthStr;

pub(super) fn size() -> (usize, usize) {
    // SAFETY: TIOCGWINSZ writes a single winsize structure.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } != 0
        || size.ws_col == 0
        || size.ws_row == 0
    {
        return (80, 24);
    }
    (
        usize::from(size.ws_col).min(1024),
        usize::from(size.ws_row).min(256),
    )
}

pub(super) fn app_name(app: App) -> String {
    let mut name = app.name().to_owned();
    name[..1].make_ascii_uppercase();
    name
}

pub(super) fn access(role: Role) -> &'static str {
    match role {
        Role::View => "只读",
        Role::Propose => "可提案",
        Role::Edit => "可编辑",
    }
}

pub(super) fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        text.to_owned()
    } else if width == 0 {
        String::new()
    } else {
        format!("{}…", super::viewer::slice(text, 0, width - 1))
    }
}

/// Keep shortcut and action together. On narrow terminals omit a lower
/// priority action instead of truncating it halfway through a key label.
pub(super) fn hints(width: usize, actions: &[&str]) -> String {
    let mut line = String::new();
    let mut used = 0;
    for action in actions.iter().filter(|s| !s.is_empty()) {
        let gap = if line.is_empty() { " " } else { "  " };
        let next = used + gap.len() + action.width();
        if next <= width {
            line.push_str(gap);
            line.push_str(action);
            used = next;
        }
    }
    line
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tone {
    Body,
    Live,
    Focus,
    Quiet,
    Alert,
    Bar,
    Heading,
    Strong,
    Hint,
}

pub(super) fn style(tone: Tone, text: &str) -> String {
    use Tone::*;
    if matches!(tone, Body)
        || !io::stdout().is_terminal()
        || std::env::var("TERM").is_ok_and(|t| t == "dumb")
    {
        return text.to_owned();
    }
    // Pair each accent with its own background. Bright cyan or yellow
    // against the terminal's default paper can disappear on a light theme.
    let sgr = match (std::env::var_os("NO_COLOR").is_none(), tone) {
        (true, Live) => "1;38;5;231;48;5;23",
        (true, Focus) => "1;38;5;231;48;5;61",
        (true, Quiet) => "1;38;5;231;48;5;60",
        (true, Alert) => "1;38;5;232;48;5;215",
        (true, Bar) => "38;5;254;48;5;236",
        (true, Heading) => "1;38;5;159;48;5;237",
        (true, Body | Strong) => "1",
        (true, Hint) => "1;38;5;222;48;5;236",
        (false, Heading | Strong | Hint) => "1",
        (false, Bar) => "7",
        (false, _) => "1;7",
    };
    format!("\x1b[{sgr}m{text}\x1b[0m")
}

pub(super) fn badge(tone: Tone, text: &str) -> String {
    style(tone, &format!(" {text} "))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hints_fit_complete_actions_in_priority_order() {
        let actions = ["Esc 返回", "Tab 切换英文大小写", "", "^Y 引用"];
        assert_eq!(hints(17, &actions), " Esc 返回");
        assert_eq!(hints(18, &actions), " Esc 返回  ^Y 引用");
        assert!(hints(5, &actions).is_empty());
        for width in 0..=80 {
            let line = hints(width, &actions);
            assert!(line.width() <= width);
            assert!(!line.contains("Tab") || line.contains("Tab 切换英文大小写"));
        }
    }

    #[test]
    fn fit_preserves_whole_graphemes_and_cells() {
        for text in ["A开👩‍💻发", "a\u{301}🌲", "", "ABCDEFG"] {
            for n in 0..15 {
                let shown = fit(text, n);
                assert!(shown.width() <= n);
                if n >= text.width() {
                    assert_eq!(shown, text);
                }
            }
        }
        assert_eq!(fit("计划A", 4), "计…");
    }
}
