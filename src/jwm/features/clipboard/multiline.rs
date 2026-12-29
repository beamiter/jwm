//! Text actions for the selected copy. Inspect borrowed lines for the picker
//! and allocate a transformed payload only when the user asks to copy it.
use super::{
    ClipboardAction, ClipboardPreview, MAX_TEXT_BYTES, directional_control, parse_color_literal,
};

// Compare complete lines without the delimiter, preserving every space, tab
// and Unicode scalar. Yield the first occurrence with its own line ending.
fn unique_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut seen = std::collections::HashSet::new();
    text.split_inclusive('\n')
        .filter(move |line| seen.insert(line.trim_end_matches(['\r', '\n'])))
}

pub(super) struct Multiline<'a> {
    text: &'a str,
    lines: usize,
    indent: &'a str,
}

impl<'a> Multiline<'a> {
    pub(super) fn parse(text: &'a str) -> Option<Self> {
        // Newlines can also occur inside an RGB/HSL literal. Keep its
        // existing actions even if a stale text button is sent directly.
        if text.len() > MAX_TEXT_BYTES
            || !text.contains('\n')
            || parse_color_literal(text).is_some()
        {
            return None;
        }
        let mut lines = 0;
        let mut nonblank = 0;
        let mut indent = "";
        for line in text.lines() {
            // lines() strips CRLF. A remaining CR or other hidden control
            // would make the result differ from what the detail pane shows.
            if line.chars().any(|c| {
                directional_control(c)
                    || (c.is_control() && c != '\t')
                    || matches!(c, '\u{2028}' | '\u{2029}')
            }) {
                return None;
            }
            lines += 1;
            if line.trim().is_empty() {
                continue;
            }
            // Compare literal spaces and tabs, never guessed tab stops.
            if nonblank == 0 {
                indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
            } else {
                let common = indent
                    .bytes()
                    .zip(line.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                indent = &indent[..common];
            }
            nonblank += 1;
        }
        (nonblank >= 2).then_some(Self {
            text,
            lines,
            indent,
        })
    }

    pub(super) fn preview(&self, id: u64) -> ClipboardPreview {
        let dedent = (!self.indent.is_empty()).then(|| {
            let unit = match (self.indent.contains(' '), self.indent.contains('\t')) {
                (true, false) => "space",
                (false, true) => "tab",
                _ => "char",
            };
            let count = self.indent.len();
            let plural = if count == 1 { "" } else { "s" };
            (ClipboardAction::Dedent, format!("{count} {unit}{plural}"))
        });
        let unique = unique_lines(self.text).count();
        ClipboardPreview {
            id,
            swatch: None,
            order: None,
            cleaned_link: None,
            json: [false; 2],
            actions: [
                Some((
                    ClipboardAction::JoinLines,
                    format!("{} lines → 1", self.lines),
                )),
                dedent,
                (unique < self.lines).then(|| {
                    (
                        ClipboardAction::UniqueLines,
                        format!("{} → {unique}", self.lines),
                    )
                }),
            ],
            shortcuts: ClipboardPreview::SINGLE_SHORTCUTS,
        }
    }

    pub(super) fn copy(self, action: ClipboardAction) -> Option<String> {
        let mut out = String::with_capacity(self.text.len());
        match action {
            ClipboardAction::JoinLines => {
                for line in self.text.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    let adjacent = out.ends_with(compact) && line.starts_with(compact);
                    if !out.is_empty() && !adjacent {
                        out.push(' ');
                    }
                    out.push_str(line);
                }
            }
            ClipboardAction::UniqueLines => {
                out.extend(unique_lines(self.text));
                if out.len() == self.text.len() {
                    return None;
                }
                // Dropping an unterminated final duplicate must not append
                // a newline to what the user pastes.
                if !self.text.ends_with('\n') && out.ends_with('\n') {
                    out.pop();
                    if out.ends_with('\r') {
                        out.pop();
                    }
                }
            }
            ClipboardAction::Dedent if !self.indent.is_empty() => {
                // Preserve relative indentation, blank lines, mixed line
                // endings, trailing spaces and the final newline if any.
                for line in self.text.split_inclusive('\n') {
                    out.push_str(line.strip_prefix(self.indent).unwrap_or(line));
                }
            }
            _ => return None,
        }
        Some(out)
    }
}

// Avoid injecting a space into hard-wrapped Chinese and Japanese text.
// Keep a word boundary for Latin and mixed-script pairs.
fn compact(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{323af}' | '，' | '！' | '？' | '；' | '：' | '（' | '）'
        | '“' | '”' | '‘' | '’'
    )
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardHistory, variant};
    use super::*;
    use ClipboardAction::{Dedent, JoinLines, UniqueLines};

    #[test]
    fn joining_preserves_inner_spaces_and_hard_wrapped_han() {
        for (text, joined) in [
            (
                "  one  two \n\t\n   three\tfour  \r\n",
                "one  two three\tfour",
            ),
            (" \t中文\r\n   段落，\n换行。\n", "中文段落，换行。"),
            ("𠀀\n汉字\nJWM\n桌面", "𠀀汉字 JWM 桌面"),
            ("A\nB\nC", "A B C"),
        ] {
            assert_eq!(variant(text, JoinLines).as_deref(), Some(joined));
        }
    }

    #[test]
    fn dedent_removes_only_the_exact_common_prefix_and_preserves_line_endings() {
        let raw = "\r\n\t if ok:  \r\n\t     go()\n \n\t else:\n\t \tstop()\r\n";
        let expected = "\r\nif ok:  \r\n    go()\n \nelse:\n\tstop()\r\n";
        assert_eq!(variant(raw, Dedent).as_deref(), Some(expected));
        assert_eq!(variant("  a\n \tb", Dedent).as_deref(), Some(" a\n\tb"));
        for text in ["\ta\n  b", "a\n  b", " a\nb"] {
            assert!(Multiline::parse(text).unwrap().preview(1).actions[1].is_none());
            assert_eq!(variant(text, Dedent), None);
        }
    }

    #[test]
    fn unique_lines_keep_first_occurrences_and_their_exact_formatting() {
        for (text, expected) in [
            (
                "first\r\nsecond\nfirst\r\nthird\nsecond",
                "first\r\nsecond\nthird",
            ),
            ("a\r\na", "a"),
            ("A\na\nA\n", "A\na\n"),
            ("  中 \r\n中\n  中 \n\t中\n中\n", "  中 \r\n中\n\t中\n"),
            ("a\n\nb\n\n \n \n", "a\n\nb\n \n"),
            ("é\ne\u{301}\né", "é\ne\u{301}"),
        ] {
            assert_eq!(variant(text, UniqueLines).as_deref(), Some(expected));
        }
        for text in ["a\nb", "a\n a", "a\na ", "a\nA"] {
            assert!(Multiline::parse(text).unwrap().preview(1).actions[2].is_none());
            assert_eq!(variant(text, UniqueLines), None);
        }
    }

    #[test]
    fn unique_lines_preview_counts_the_full_copy_and_preserves_the_original() {
        let first = "界".repeat(900);
        let raw = format!("{first}\n{first}\nmatch");
        let mut history = ClipboardHistory::new();
        history.record(&raw, 1);
        let id = history.entries[0].id;
        let detail = history.detail(id, raw.find("match").unwrap()).unwrap();
        assert_eq!(detail.body, "…match");
        let actions = detail.clipboard.unwrap().actions;
        assert_eq!(actions[1], None);
        assert_eq!(actions[2], Some((UniqueLines, "3 → 2".into())));
        assert!(history.entries[0].text_actions.get().is_some());
        assert_eq!(variant(&raw, UniqueLines), Some(format!("{first}\nmatch")));
        assert_eq!(
            history.detail(id, 0).unwrap().clipboard.unwrap().actions,
            actions
        );
    }

    #[test]
    fn text_actions_require_two_visible_lines_and_leave_color_actions_alone() {
        for text in [
            "one line\n",
            "\n\t\n  one line \n ",
            "\nhttps://user:password@example.org\n",
            "rgb(255,\n 0, 0)",
            "a\nb\0",
            "a\na\nb\u{202e}",
            "a\nb\rc",
            "a\nb\u{2028}c",
        ] {
            assert_eq!(variant(text, JoinLines), None);
            assert_eq!(variant(text, Dedent), None);
            assert_eq!(variant(text, UniqueLines), None);
        }
    }

    #[test]
    fn search_excerpt_is_bounded_but_actions_use_the_complete_copy() {
        let first = "界".repeat(900);
        let raw = format!("  {first}\n  match");
        let mut history = ClipboardHistory::new();
        history.record(&raw, 1);
        let id = history.entries[0].id;
        let detail = history.detail(id, raw.find("match").unwrap()).unwrap();
        assert_eq!(detail.body, "…match");
        let preview = detail.clipboard.unwrap();
        assert_eq!(preview.id, id);
        assert_eq!(preview.actions[0], Some((JoinLines, "2 lines → 1".into())));
        assert_eq!(preview.actions[1], Some((Dedent, "2 spaces".into())));
        assert_eq!(preview.actions[2], None);
        assert_eq!(variant(&raw, JoinLines), Some(format!("{first} match")));
        assert_eq!(variant(&raw, Dedent), Some(format!("{first}\nmatch")));
    }

    #[test]
    fn output_stays_within_the_history_budget_even_for_many_lines() {
        let text = "a\n".repeat(MAX_TEXT_BYTES / 2);
        assert_eq!(variant(&text, JoinLines).unwrap().len(), MAX_TEXT_BYTES - 1);
        assert_eq!(variant(&text, UniqueLines).as_deref(), Some("a\n"));
        let too_long = text + "x";
        assert_eq!(variant(&too_long, JoinLines), None);
        assert_eq!(variant(&too_long, UniqueLines), None);
    }
}
