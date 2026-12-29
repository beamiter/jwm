//! Small Markdown formatting transactions shared by native Notes actions.
use super::Editor;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormatAction {
    Bold,
    Italic,
    InlineCode,
    Heading,
    Bullet,
    Task,
    ToggleTask,
    Quote,
}

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINES: usize = 100_000;

impl Editor {
    /// Continue an actual list item at the end of a line. The Markdown
    /// parser excludes fences, front matter and lines that only look like lists.
    pub(crate) fn continue_list(&mut self) -> bool {
        use pulldown_cmark::{Event, Options, Parser, Tag};
        if self.monospace
            || !self.preedit.is_empty()
            || self.cursor != self.anchor
            || self.text.len() > crate::preview::MAX_PREVIEW_BYTES
            || self.cursor != self.line_end()
        {
            return false;
        }
        let start = self.line_start();
        let line = &self.text[start..self.cursor];
        let rest = line.trim_start_matches([' ', '\t']);
        let indent = &line[..line.len() - rest.len()];
        let (prefix, next) = if let Some((size, _)) = task_prefix(rest) {
            (size, format!("{}[ ] ", &rest[..2]))
        } else if let Some(size) = list_prefix(rest) {
            (size, rest[..size].to_owned())
        } else {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=9).contains(&digits)
                || !matches!(rest.as_bytes().get(digits..digits + 2), Some(b". " | b") "))
            {
                return false;
            }
            let number = rest[..digits]
                .parse::<u32>()
                .expect("one to nine ASCII digits");
            if number == 999_999_999 {
                return false;
            }
            let separator = &rest[digits..digits + 2];
            (digits + 2, format!("{:0digits$}{separator}", number + 1))
        };
        let marker = start + indent.len();
        let options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS | Options::ENABLE_TASKLISTS;
        let item = Parser::new_ext(&self.text, options)
            .into_offset_iter()
            .take_while(|(_, range)| range.start <= marker)
            .any(|(event, range)| {
                matches!(event, Event::Start(Tag::Item))
                    && range.start >= start
                    && range.end > marker
            });
        if !item {
            return false;
        }
        if rest[prefix..].trim().is_empty() {
            self.select(start..self.cursor);
            self.insert("");
        } else {
            self.insert(&format!("{}{indent}{next}", self.local_newline()));
        }
        true
    }

    /// Apply one undoable edit. Content selection keeps its direction and the
    /// current composition is left to the input method before formatting.
    pub(crate) fn format_markdown(&mut self, action: FormatAction, limit: usize) -> bool {
        if !self.preedit.is_empty() || self.text.len() > MAX_BYTES {
            return false;
        }
        match action {
            FormatAction::Bold => self.markdown_inline("**", false, limit),
            FormatAction::Italic => self.markdown_inline("_", false, limit),
            FormatAction::InlineCode => self.markdown_inline("`", true, limit),
            _ => self.markdown_lines(action, limit),
        }
    }

    fn markdown_inline(&mut self, marker: &str, code: bool, limit: usize) -> bool {
        let selection = self.selection();
        let selected = &self.text[selection.clone()];
        if selected.contains(['\r', '\n']) {
            return false;
        }
        let before = &self.text[..selection.start];
        let after = &self.text[selection.end..];
        let surrounds = if code {
            let padding = usize::from(before.ends_with(' ') && after.starts_with(' '));
            let left = before[..before.len() - padding]
                .bytes()
                .rev()
                .take_while(|byte| *byte == b'`')
                .count();
            let right = after[padding..]
                .bytes()
                .take_while(|byte| *byte == b'`')
                .count();
            (left > 0 && left == right).then_some(left + padding)
        } else {
            (before.ends_with(marker) && after.starts_with(marker)).then_some(marker.len())
        };
        let (range, replacement, new_selection) = if let Some(width) = surrounds {
            let start = selection.start - width;
            (
                start..selection.end + width,
                selected.to_owned(),
                start..start + selected.len(),
            )
        } else if selected.len() >= marker.len() * 2
            && selected.starts_with(marker)
            && selected.ends_with(marker)
            && (!code || !selected[1..selected.len() - 1].contains('`'))
        {
            let inner = &selected[marker.len()..selected.len() - marker.len()];
            (
                selection.clone(),
                inner.to_owned(),
                selection.start..selection.start + inner.len(),
            )
        } else {
            let fence = if code {
                let width = selected
                    .split(|c| c != '`')
                    .map(str::len)
                    .max()
                    .unwrap_or(0)
                    + 1;
                "`".repeat(width)
            } else {
                marker.to_owned()
            };
            // CommonMark strips these spaces around code containing backticks,
            // preserving the selected code's literal leading/trailing backtick.
            let padding = code
                && (selected.starts_with('`')
                    || selected.ends_with('`')
                    || selected.starts_with(' ')
                        && selected.ends_with(' ')
                        && selected.chars().any(|c| c != ' '));
            let pad = if padding { " " } else { "" };
            let replacement = format!("{fence}{pad}{selected}{pad}{fence}");
            let start = selection.start + fence.len() + usize::from(padding);
            (
                selection.clone(),
                replacement,
                start..start + selected.len(),
            )
        };
        self.markdown_transaction(range, replacement, new_selection, limit)
    }

    fn markdown_transaction(
        &mut self,
        range: Range<usize>,
        replacement: String,
        selection: Range<usize>,
        limit: usize,
    ) -> bool {
        if self.text.len() - range.len() + replacement.len() > limit.min(MAX_BYTES)
            || self.text[range.clone()] == replacement
        {
            return false;
        }
        let reverse = self.cursor < self.anchor;
        self.select(range);
        self.insert(&replacement);
        self.select(selection);
        if reverse {
            std::mem::swap(&mut self.cursor, &mut self.anchor);
        }
        true
    }

    fn markdown_lines(&mut self, action: FormatAction, limit: usize) -> bool {
        let selection = self.selection();
        let start = self.line_start_at(selection.start);
        let last = self.before_crlf(selection.end);
        let end = if !selection.is_empty() && last == self.line_start_at(last) {
            last
        } else {
            last + Self::through_line_break(&self.text[last..])
        };
        let mut lines = Vec::new();
        let mut at = start;
        loop {
            let width = Self::through_line_break(&self.text[at..end]);
            let line = &self.text[at..at + width];
            let content = line.trim_end_matches(['\r', '\n']);
            let indent = content
                .bytes()
                .take_while(|byte| matches!(byte, b' ' | b'\t'))
                .count();
            let rest = &content[indent..];
            let existing = prefix(rest, action);
            if lines.len() == MAX_LINES {
                return false;
            }
            lines.push((at, width, indent, existing));
            at += width;
            if at >= end {
                break;
            }
        }
        let remove = action != FormatAction::ToggleTask
            && lines.iter().all(|(_, _, _, existing)| existing.is_some());
        let completed = action == FormatAction::ToggleTask
            && lines.iter().all(|&(at, _, indent, _)| {
                task_prefix(&self.text[at + indent..]).is_some_and(|(_, checked)| checked)
            });
        let mut replacement = String::with_capacity(end - start + lines.len() * 6);
        let mut changes = Vec::with_capacity(lines.len());
        for (at, width, indent, existing) in lines {
            let insertion = at + indent;
            let rest = &self.text[insertion..at + width];
            let (removed, added) = if remove {
                (existing.unwrap_or(0), "")
            } else {
                match action {
                    FormatAction::Heading => (heading_prefix(rest).unwrap_or(0), "## "),
                    FormatAction::Bullet => (
                        task_prefix(rest)
                            .map(|(length, _)| length)
                            .or_else(|| list_prefix(rest))
                            .unwrap_or(0),
                        "- ",
                    ),
                    FormatAction::Task => {
                        if let Some((length, checked)) = task_prefix(rest) {
                            (length, if checked { "- [x] " } else { "- [ ] " })
                        } else {
                            (list_prefix(rest).unwrap_or(0), "- [ ] ")
                        }
                    }
                    FormatAction::ToggleTask => (
                        task_prefix(rest)
                            .map(|(length, _)| length)
                            .or_else(|| list_prefix(rest))
                            .unwrap_or(0),
                        if completed { "- [ ] " } else { "- [x] " },
                    ),
                    FormatAction::Quote => (0, "> "),
                    _ => unreachable!(),
                }
            };
            replacement.push_str(&self.text[at..insertion]);
            replacement.push_str(added);
            replacement.push_str(&rest[removed..]);
            if self.text.len() - (end - start) + replacement.len() > limit.min(MAX_BYTES) {
                return false;
            }
            changes.push((insertion, removed, added.len()));
        }
        let map = |offset: usize| {
            let mut mapped = offset;
            for &(at, removed, added) in &changes {
                if offset < at {
                    break;
                }
                mapped = mapped - removed.min(offset - at) + added;
            }
            mapped
        };
        self.markdown_transaction(
            start..end,
            replacement,
            map(selection.start)..map(selection.end),
            limit,
        )
    }
}

fn heading_prefix(text: &str) -> Option<usize> {
    let count = text.bytes().take_while(|byte| *byte == b'#').count();
    ((1..=6).contains(&count) && text.as_bytes().get(count) == Some(&b' ')).then_some(count + 1)
}

fn list_prefix(text: &str) -> Option<usize> {
    (matches!(text.as_bytes().first(), Some(b'-' | b'*' | b'+'))
        && text.as_bytes().get(1) == Some(&b' '))
    .then_some(2)
}

fn task_prefix(text: &str) -> Option<(usize, bool)> {
    let list = list_prefix(text)?;
    match text.as_bytes().get(list..list + 4)? {
        b"[ ] " => Some((list + 4, false)),
        b"[x] " | b"[X] " => Some((list + 4, true)),
        _ => None,
    }
}

fn prefix(text: &str, action: FormatAction) -> Option<usize> {
    match action {
        FormatAction::Heading => text.starts_with("## ").then_some(3),
        FormatAction::Bullet => {
            if task_prefix(text).is_none() {
                list_prefix(text)
            } else {
                None
            }
        }
        FormatAction::Task | FormatAction::ToggleTask => {
            task_prefix(text).map(|(length, _)| length)
        }
        FormatAction::Quote => text.starts_with("> ").then_some(2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continue_list_preserves_line_endings_and_exits_on_empty_items() {
        for (source, expected) in [
            ("- [x] 已完成", "- [x] 已完成\n- [ ] "),
            ("* bird", "* bird\n* "),
            ("09. item", "09. item\n10. "),
            ("1) one\r\n2) two", "1) one\r\n2) two\r\n3) "),
            ("+ one\r+ two", "+ one\r+ two\r+ "),
            ("- outer\n  - inner", "- outer\n  - inner\n  - "),
            ("- one\n- ", "- one\n"),
            ("- [ ] ", ""),
        ] {
            let mut editor = Editor::new(source.into());
            editor.select(source.len()..source.len());
            assert!(editor.continue_list(), "{source:?}");
            assert_eq!(editor.text, expected);
            editor.undo(false);
            assert_eq!(editor.text, source);
        }
    }

    #[test]
    fn examples_and_composition_never_trigger_marker_insertion() {
        for source in [
            "~~~md\n- example",
            "    - example",
            "* * *",
            "plain line",
            "0000000000. item",
        ] {
            let mut editor = Editor::new(source.into());
            editor.select(source.len()..source.len());
            assert!(!editor.continue_list(), "{source:?}");
            assert_eq!(editor.text, source);
        }
        let mut editor = Editor::new("- 任务".into());
        editor.select_all();
        assert!(!editor.continue_list());
        editor.anchor = editor.cursor;
        editor.preedit = "输入".into();
        assert!(!editor.continue_list());
    }

    #[test]
    fn unicode_inline_actions_keep_reverse_selection_and_one_undo_transaction() {
        for action in [
            FormatAction::Bold,
            FormatAction::Italic,
            FormatAction::InlineCode,
        ] {
            let source = "前 中e\u{301}👩‍💻 后\r\n";
            let mut edit = Editor::new(source.into());
            edit.cursor = "前 ".len();
            edit.anchor = source.find(" 后").unwrap();
            let selected = edit.text[edit.selection()].to_owned();
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert!(edit.cursor < edit.anchor);
            assert_eq!(&edit.text[edit.selection()], selected);
            assert_eq!(edit.undo.len(), 1);
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert_eq!(edit.text, source);
            assert_eq!(&edit.text[edit.selection()], selected);
            edit.undo(false);
            edit.undo(false);
            assert_eq!(edit.text, source);
            edit.undo(true);
            assert_eq!(&edit.text[edit.selection()], "");
        }
    }

    #[test]
    fn empty_insertion_keeps_caret_inside_markers_and_repeated_action_removes_them() {
        for (action, expected, cursor) in [
            (FormatAction::Bold, "****", 2),
            (FormatAction::Italic, "__", 1),
            (FormatAction::InlineCode, "``", 1),
        ] {
            let mut edit = Editor::default();
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert_eq!(edit.text, expected);
            assert_eq!(edit.cursor, cursor);
            assert!(edit.selection().is_empty());
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert!(edit.text.is_empty());
        }
        let mut edit = Editor::new("a`b".into());
        edit.select_all();
        assert!(edit.format_markdown(FormatAction::InlineCode, MAX_BYTES));
        assert_eq!(edit.text, "``a`b``");
    }

    #[test]
    fn line_commands_preserve_indent_mixed_newlines_and_exact_content_selection() {
        let source = "  甲\r\n\t乙\r丙\n尾";
        for (action, expected) in [
            (FormatAction::Heading, "  ## 甲\r\n\t## 乙\r丙\n尾"),
            (FormatAction::Bullet, "  - 甲\r\n\t- 乙\r丙\n尾"),
            (FormatAction::Task, "  - [ ] 甲\r\n\t- [ ] 乙\r丙\n尾"),
            (FormatAction::Quote, "  > 甲\r\n\t> 乙\r丙\n尾"),
        ] {
            let mut edit = Editor::new(source.into());
            edit.cursor = 2;
            edit.anchor = source.find('丙').unwrap();
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert_eq!(edit.text, expected);
            assert!(edit.cursor < edit.anchor);
            assert_eq!(edit.undo.len(), 1);
            assert!(edit.text[edit.selection()].ends_with('\r'));
            assert!(edit.format_markdown(action, MAX_BYTES));
            assert_eq!(edit.text, source);
            assert_eq!((edit.cursor, edit.anchor), (2, source.find('丙').unwrap()));
            edit.undo(false);
            assert_eq!(edit.text, expected);
            edit.undo(false);
            assert_eq!(edit.text, source);
        }
    }

    #[test]
    fn tasks_toggle_together_and_empty_last_lines_receive_a_prefix() {
        let mut edit = Editor::new("  - [ ] 甲\r\n\t+ [X] 乙\nplain".into());
        edit.select_all();
        assert!(edit.format_markdown(FormatAction::ToggleTask, MAX_BYTES));
        assert_eq!(edit.text, "  - [x] 甲\r\n\t- [x] 乙\n- [x] plain");
        assert!(edit.format_markdown(FormatAction::ToggleTask, MAX_BYTES));
        assert_eq!(edit.text, "  - [ ] 甲\r\n\t- [ ] 乙\n- [ ] plain");
        let mut edit = Editor::new("first\r\n".into());
        edit.select(edit.text.len()..edit.text.len());
        assert!(edit.format_markdown(FormatAction::Bullet, MAX_BYTES));
        assert_eq!(edit.text, "first\r\n- ");
        assert_eq!(edit.cursor, edit.text.len());
    }

    #[test]
    fn code_edges_and_small_budgets_roundtrip_without_losing_the_selected_text() {
        for source in ["a`b", "字`", "`", "  字  ", "   "] {
            let mut edit = Editor::new(source.into());
            edit.select_all();
            assert!(edit.format_markdown(FormatAction::InlineCode, MAX_BYTES));
            assert_eq!(&edit.text[edit.selection()], source);
            assert!(edit.format_markdown(FormatAction::InlineCode, MAX_BYTES));
            assert_eq!(edit.text, source);
        }
        let mut edit = Editor::new("word".into());
        edit.select_all();
        assert!(!edit.format_markdown(FormatAction::Bold, 7));
        assert_eq!(edit.text, "word");
        assert!(edit.format_markdown(FormatAction::Bold, 8));
        assert_eq!(edit.text, "**word**");
        assert!(edit.format_markdown(FormatAction::Bold, 4));
        assert_eq!(edit.text, "word");
        let mut edit = Editor::new("\n".repeat(MAX_LINES + 1));
        edit.select_all();
        assert!(!edit.format_markdown(FormatAction::Task, MAX_BYTES));
        assert!(edit.undo.is_empty());
    }

    #[test]
    fn composition_multiline_inline_and_growth_limits_do_not_record_edits() {
        let mut edit = Editor::new("first\r\nsecond".into());
        edit.select_all();
        assert!(!edit.format_markdown(FormatAction::Bold, MAX_BYTES));
        edit.select(0..5);
        edit.preedit = "输入中".into();
        assert!(!edit.format_markdown(FormatAction::Heading, MAX_BYTES));
        assert_eq!(edit.revision, 0);
        assert!(edit.undo.is_empty());
        let mut edit = Editor::new("x".repeat(MAX_BYTES));
        assert!(!edit.format_markdown(FormatAction::Bold, MAX_BYTES));
        assert_eq!(edit.revision, 0);
    }
}
