//! Literal document search and explicit, undoable replacement operations.
use crate::editor::Editor;
use unicode_segmentation::UnicodeSegmentation;

const MAX_QUERY_BYTES: usize = 4096;
const MAX_MATCHES: usize = 100_000;
const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;

fn valid_query(query: &str) -> bool {
    !query.is_empty() && query.len() <= MAX_QUERY_BYTES && !query.contains(['\r', '\n', '\0'])
}

#[derive(Default)]
pub(crate) struct Find {
    pub enabled: bool,
    pub query: Editor,
    pub replace_enabled: bool,
    pub replacement: Editor,
    pub total: usize,
    offsets: Vec<usize>,
    truncated: bool,
    current: Option<(usize, usize)>,
    revisions: Option<(u64, u64)>,
}
impl Find {
    /// Seed a literal query without editing or moving the source selection.
    pub fn use_selection(&mut self, editor: &Editor) -> bool {
        let range = editor.selection();
        let Some(query) = editor.text.get(range.clone()) else {
            return false;
        };
        if !valid_query(query) {
            return false;
        }
        let mut offsets = Vec::new();
        let mut truncated = false;
        for (offset, _) in editor.text.match_indices(query) {
            if offsets.len() == MAX_MATCHES {
                truncated = true;
                break;
            }
            offsets.push(offset);
        }
        let current = offsets.binary_search(&range.start).ok();
        // Do not move to a different result if existing non-overlap semantics
        // would skip the chosen occurrence.
        let Some(current) = current else {
            return false;
        };
        self.query = Editor::new(query.to_owned());
        self.query.select_all();
        self.total = offsets.len();
        self.offsets = offsets;
        self.truncated = truncated;
        self.current = Some((current, range.start));
        self.revisions = Some((editor.revision, self.query.revision));
        self.enabled = true;
        true
    }

    pub fn sync(&mut self, editor: &mut Editor) {
        self.refresh(editor, true);
    }

    pub fn document_edited(&mut self, editor: &mut Editor) {
        self.refresh(editor, false);
    }

    fn refresh(&mut self, editor: &mut Editor, select_match: bool) {
        let revisions = (editor.revision, self.query.revision);
        if self.revisions == Some(revisions) {
            return;
        }
        self.revisions = Some(revisions);
        self.total = 0;
        self.current = None;
        self.offsets.clear();
        self.truncated = false;
        if !valid_query(&self.query.text) {
            return;
        }
        for (offset, _) in editor.text.match_indices(&self.query.text) {
            if self.offsets.len() == MAX_MATCHES {
                self.truncated = true;
                break;
            }
            self.offsets.push(offset);
        }
        self.total = self.offsets.len();
        let selection = editor.selection();
        if select_match {
            self.select_after(editor, selection.start);
        } else if selection.len() == self.query.text.len()
            && let Ok(index) = self.offsets.binary_search(&selection.start)
        {
            self.current = Some((index, selection.start));
        }
    }

    fn select_after(&mut self, editor: &mut Editor, at: usize) {
        if self.offsets.is_empty() {
            self.current = None;
            return;
        }
        let index = self.offsets.partition_point(|&offset| offset < at) % self.offsets.len();
        let offset = self.offsets[index];
        self.current = Some((index, offset));
        editor.select(offset..offset + self.query.text.len());
    }

    pub fn navigate(&mut self, editor: &mut Editor, backwards: bool) {
        self.sync(editor);
        if self.offsets.is_empty() {
            return;
        }
        let selection = editor.selection();
        if backwards {
            let before = self
                .offsets
                .partition_point(|&offset| offset < selection.start);
            let index = before.checked_sub(1).unwrap_or(self.offsets.len() - 1);
            let offset = self.offsets[index];
            self.current = Some((index, offset));
            editor.select(offset..offset + self.query.text.len());
        } else {
            self.select_after(editor, selection.end);
        }
    }

    fn validate_replacement(&self, editor: &Editor) -> Result<(), String> {
        if !editor.preedit.is_empty()
            || !self.query.preedit.is_empty()
            || !self.replacement.preedit.is_empty()
        {
            return Err("请先完成输入法组词，再执行替换。".into());
        }
        if !valid_query(&self.query.text) {
            return Err("请输入不超过 4096 字节的单行查找文本。".into());
        }
        if self.replacement.text.contains(['\r', '\n', '\0']) {
            return Err("替换文本必须为单行且不能含有空字节。".into());
        }
        if editor.text.len() > MAX_DOCUMENT_BYTES
            || self.replacement.text.len() > MAX_DOCUMENT_BYTES
        {
            return Err("文档或替换文本超过 8 MiB，未修改文档。".into());
        }
        Ok(())
    }

    fn result_length(&self, editor: &Editor, count: usize, limit: usize) -> Result<usize, String> {
        let length = self
            .query
            .text
            .len()
            .checked_mul(count)
            .and_then(|removed| editor.text.len().checked_sub(removed))
            .zip(self.replacement.text.len().checked_mul(count))
            .and_then(|(remaining, inserted)| remaining.checked_add(inserted));
        length
            .filter(|&length| length <= limit.min(MAX_DOCUMENT_BYTES))
            .ok_or_else(|| "替换后的文档超过 8 MiB，未修改文档。".into())
    }

    /// Replace only an exact selected result. A stale or unrelated selection
    /// first reveals the next match and leaves the source unchanged.
    /// The host supplies the available decoded byte budget after accounting
    /// for BOM and newline encoding, and calls Notes::edited on true.
    pub fn replace_current(&mut self, editor: &mut Editor, limit: usize) -> Result<bool, String> {
        self.validate_replacement(editor)?;
        self.document_edited(editor);
        let selection = editor.selection();
        let exact = selection.len() == self.query.text.len()
            && self.offsets.binary_search(&selection.start).is_ok()
            && editor.text.get(selection.clone()) == Some(self.query.text.as_str());
        if !exact {
            self.select_after(editor, selection.start);
            return Ok(false);
        }
        if self.query.text == self.replacement.text {
            self.select_after(editor, selection.end);
            return Ok(false);
        }
        self.result_length(editor, 1, limit)?;
        let end = selection.start + self.replacement.text.len();
        editor.insert(&self.replacement.text);
        self.document_edited(editor);
        self.select_after(editor, end);
        Ok(true)
    }

    /// Build the complete bounded replacement before recording one editor edit.
    /// `limit` excludes the host document's BOM/newline encoding overhead.
    /// No-op, stale composition, excessive matches and growth errors preserve
    /// source bytes, source selection and undo history.
    pub fn replace_all(&mut self, editor: &mut Editor, limit: usize) -> Result<usize, String> {
        self.validate_replacement(editor)?;
        self.document_edited(editor);
        if self.truncated {
            return Err("匹配超过 100000 处，请缩小查找范围后再全部替换。".into());
        }
        if self.total == 0 || self.query.text == self.replacement.text {
            return Ok(0);
        }
        let length = self.result_length(editor, self.total, limit)?;
        let start = self.offsets[0];
        let end = self.offsets[self.total - 1] + self.query.text.len();
        let replaced_len = length - (editor.text.len() - (end - start));
        let mut replacement = String::with_capacity(replaced_len);
        let mut previous = start;
        let old_cursor = editor.cursor;
        let mut mapped_cursor = old_cursor;
        let mut prior_removed = 0;
        let mut prior_inserted = 0;
        for &offset in &self.offsets {
            replacement.push_str(&editor.text[previous..offset]);
            replacement.push_str(&self.replacement.text);
            previous = offset + self.query.text.len();
            if old_cursor >= offset {
                mapped_cursor = if old_cursor < previous {
                    offset - prior_removed + prior_inserted + self.replacement.text.len()
                } else {
                    old_cursor - prior_removed - self.query.text.len()
                        + prior_inserted
                        + self.replacement.text.len()
                };
            }
            prior_removed += self.query.text.len();
            prior_inserted += self.replacement.text.len();
        }
        let count = self.total;
        editor.select(start..end);
        editor.insert(&replacement);
        // Replacement text may join a combining sequence across either edge.
        let cursor = editor
            .text
            .grapheme_indices(true)
            .map(|(offset, _)| offset)
            .chain(std::iter::once(editor.text.len()))
            .take_while(|&offset| offset <= mapped_cursor)
            .last()
            .unwrap_or(0);
        editor.select(cursor..cursor);
        self.document_edited(editor);
        Ok(count)
    }
    fn current_index(&self, editor: &Editor) -> Option<usize> {
        let (index, offset) = self.current?;
        (self.revisions == Some((editor.revision, self.query.revision))
            && editor.selection() == (offset..offset + self.query.text.len()))
            .then_some(index)
    }

    pub fn has_current_match(&self, editor: &Editor) -> bool {
        self.current_index(editor).is_some()
    }

    pub fn label(&self, editor: &Editor) -> String {
        if self.query.text.is_empty() {
            "区分大小写 · 文本查找".into()
        } else if !valid_query(&self.query.text) {
            "请输入不超过 4096 字节的单行文本".into()
        } else if self.truncated {
            "100000+ 处匹配 · 显示前 100000 处".into()
        } else if self.total == 0 {
            "无匹配".into()
        } else if let Some(index) = self.current_index(editor) {
            format!("{} / {}", index + 1, self.total)
        } else {
            format!("{} 处匹配", self.total)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replace_current_requires_a_live_match_and_moves_past_inserted_text() {
        let mut editor = Editor::new("cat and cat".into());
        let mut find = Find::default();
        find.query.insert("cat");
        find.replacement.insert("catfish");
        editor.select(4..7);
        assert!(
            !find
                .replace_current(&mut editor, MAX_DOCUMENT_BYTES)
                .unwrap()
        );
        assert_eq!(editor.text, "cat and cat");
        assert_eq!(editor.selection(), 8..11);
        assert!(
            find.replace_current(&mut editor, MAX_DOCUMENT_BYTES)
                .unwrap()
        );
        assert_eq!(editor.text, "cat and catfish");
        assert_eq!(editor.selection(), 0..3);
        assert!(
            find.replace_current(&mut editor, MAX_DOCUMENT_BYTES)
                .unwrap()
        );
        assert_eq!(editor.text, "catfish and catfish");
        assert_eq!(editor.selection(), 12..15);
        assert_eq!(editor.revision, 2);
    }

    #[test]
    fn replacement_errors_and_noops_preserve_source_and_selection() {
        let mut editor = Editor::new("x".into());
        let mut find = Find::default();
        let initial = editor.selection();
        for query in ["", "\r", "\n", "\0"] {
            find.query = Editor::new(query.into());
            assert!(
                find.replace_current(&mut editor, MAX_DOCUMENT_BYTES)
                    .is_err()
            );
            assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
            assert_eq!(editor.selection(), initial);
            assert_eq!(editor.revision, 0);
        }
        find.query = Editor::new("x".into());
        find.replacement = Editor::new("x".into());
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            0
        );
        assert_eq!(editor.selection(), initial);
        find.replacement = Editor::new("y".repeat(MAX_DOCUMENT_BYTES + 1));
        assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
        find.replacement = Editor::new("z".into());
        editor.preedit = "组词".into();
        assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
        assert_eq!(editor.text, "x");
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn cached_matches_bound_dense_documents_and_replace_all_never_partially_edits() {
        let text = "a".repeat(MAX_MATCHES + 5);
        let mut editor = Editor::new(text.clone());
        let mut find = Find::default();
        find.query.insert("a");
        find.sync(&mut editor);
        assert_eq!(find.offsets.len(), MAX_MATCHES);
        assert!(find.label(&editor).starts_with("100000+"));
        editor.select(MAX_MATCHES - 1..MAX_MATCHES);
        find.navigate(&mut editor, false);
        assert_eq!(editor.selection(), 0..1);
        find.navigate(&mut editor, true);
        assert_eq!(editor.selection(), MAX_MATCHES - 1..MAX_MATCHES);
        find.replacement.insert("b");
        let selection = editor.selection();
        assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
        assert_eq!(editor.text, text);
        assert_eq!(editor.selection(), selection);
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn replacement_is_literal_nonoverlapping_and_preserves_mixed_line_terminators() {
        let source = "aba\r\n中aba\naba\r尾";
        let mut editor = Editor::new(source.into());
        editor.select_all();
        let mut find = Find::default();
        find.query.insert("aba");
        find.replacement.insert("🙂");
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            3
        );
        assert_eq!(editor.text, "🙂\r\n中🙂\n🙂\r尾");
        assert_eq!(editor.cursor, editor.text.len());
        assert_eq!(editor.revision, 1);
        find.query.select_all();
        find.query.insert("🙂");
        find.replacement.select_all();
        find.replacement.insert("");
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            3
        );
        assert_eq!(editor.text, "\r\n中\n\r尾");
        assert_eq!(editor.revision, 2);
        assert_eq!(editor.cursor, editor.text.len());
        let mut editor = Editor::new("ababa".into());
        find.query = Editor::new("aba".into());
        find.replacement = Editor::new("$1\\".into());
        find.revisions = None;
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            1
        );
        assert_eq!(editor.text, "$1\\ba");
    }

    #[test]
    fn actual_encoded_byte_budget_and_multiline_replacement_are_checked_before_editing() {
        let mut editor = Editor::new("x\ny".into());
        let mut find = Find::default();
        find.query.insert("x");
        find.replacement.insert("xx");
        find.sync(&mut editor);
        let selection = editor.selection();
        assert!(find.replace_current(&mut editor, 3).is_err());
        assert!(find.replace_all(&mut editor, 3).is_err());
        assert_eq!(editor.text, "x\ny");
        assert_eq!(editor.selection(), selection);
        assert_eq!(editor.revision, 0);
        assert_eq!(find.replace_all(&mut editor, 4).unwrap(), 1);
        assert_eq!(editor.text, "xx\ny");
        for value in ["first\nsecond", "first\rsecond", "first\0second"] {
            find.replacement = Editor::new(value.into());
            assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
            assert_eq!(editor.revision, 1);
        }
    }

    #[test]
    fn expanded_result_is_checked_before_mutation() {
        let mut editor = Editor::new("x\n".repeat(MAX_MATCHES));
        let mut find = Find::default();
        find.query.insert("x");
        find.replacement.insert(&"long".repeat(32));
        let source = editor.text.clone();
        let selection = editor.selection();
        assert!(find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).is_err());
        assert_eq!(editor.text, source);
        assert_eq!(editor.selection(), selection);
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn cached_navigation_keeps_order_wrap_and_reuses_the_bounded_index() {
        let offsets = [4, 10, 20, 54];
        let mut source = " ".repeat(60);
        for offset in offsets {
            source.replace_range(offset..offset + 3, "hit");
        }
        let mut editor = Editor::new(source);
        let mut find = Find::default();
        find.query.insert("hit");
        find.sync(&mut editor);
        let allocation = find.offsets.as_ptr();
        for (selection, backwards, expected) in [
            (10..14, false, 20),
            (10..14, true, 4),
            (13..17, false, 20),
            (13..17, true, 10),
            (0..0, true, 54),
            (54..58, false, 4),
        ] {
            editor.select(selection);
            find.navigate(&mut editor, backwards);
            assert_eq!(editor.selection(), expected..expected + 3);
            assert_eq!(find.offsets.as_ptr(), allocation);
            assert_eq!(editor.revision, 0);
        }
    }

    #[test]
    fn find_selection_keeps_the_selected_unicode_occurrence() {
        let term = "编译🙂Error";
        let text = format!("{term} 编译🙂error {term}");
        let mut editor = Editor::new(text);
        let second = editor.text.rfind(term).unwrap();
        editor.anchor = second + term.len();
        editor.cursor = second;
        let mut find = Find::default();
        find.query.insert("previous");
        find.sync(&mut editor);
        assert!(find.use_selection(&editor));
        assert_eq!((find.current_index(&editor), find.total), (Some(1), 2));
        assert_eq!(find.query.text, term);
        assert_eq!(editor.cursor, second);
        assert_eq!(editor.anchor, second + term.len());
        find.navigate(&mut editor, false);
        assert_eq!(editor.selection(), 0..term.len());
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn find_selection_ignores_empty_multiline_and_overlapping_ranges() {
        let mut editor = Editor::new("ababa\r\nend".into());
        let mut find = Find::default();
        find.query.insert("end");
        for range in [0..0, 4..8, 2..5] {
            editor.select(range.clone());
            assert!(!find.use_selection(&editor));
            assert_eq!(editor.selection(), range);
            assert_eq!(find.query.text, "end");
            assert!(!find.enabled);
        }
    }

    #[test]
    fn find_only_marks_the_actual_selection_as_current() {
        let mut editor = Editor::new("前猫 后猫".into());
        let mut find = Find::default();
        find.query.insert("猫");
        find.sync(&mut editor);
        assert_eq!(find.label(&editor), "1 / 2");
        assert!(find.has_current_match(&editor));

        editor.select(0..3);
        assert_eq!(find.label(&editor), "2 处匹配");
        assert!(!find.has_current_match(&editor));

        find.navigate(&mut editor, true);
        assert_eq!(find.label(&editor), "2 / 2");
        assert_eq!(&editor.text[editor.selection()], "猫");
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn unicode_wrap_empty_missing_and_edits() {
        let mut editor = Editor::new("前🙂猫 后🙂猫".into());
        let mut find = Find::default();
        find.query.insert("🙂猫");
        find.sync(&mut editor);
        assert_eq!(find.total, 2);
        assert_eq!(&editor.text[editor.selection()], "🙂猫");
        assert_eq!(editor.selection().start, 3);
        find.navigate(&mut editor, true);
        assert_eq!(find.current_index(&editor), Some(1));
        find.navigate(&mut editor, false);
        assert_eq!(find.current_index(&editor), Some(0));
        assert_eq!(editor.revision, 0);
        editor.insert("替换");
        let cursor = editor.cursor;
        find.document_edited(&mut editor);
        assert_eq!(editor.cursor, cursor);
        assert!(editor.selection().is_empty());
        assert_eq!(find.total, 1);
        assert_eq!(find.label(&editor), "1 处匹配");
        assert!(!find.has_current_match(&editor));
        find.navigate(&mut editor, false);
        assert_eq!(&editor.text[editor.selection()], "🙂猫");
        find.query.select_all();
        find.query.insert("missing");
        let selection = editor.selection();
        find.sync(&mut editor);
        find.navigate(&mut editor, false);
        assert_eq!(find.total, 0);
        assert_eq!(editor.selection(), selection);
        find.query.select_all();
        find.query.insert("");
        find.sync(&mut editor);
        assert_eq!(find.total, 0);
    }
}
