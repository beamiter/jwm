//! Literal document search and explicit, undoable replacement operations.
use crate::editor::Editor;
use std::{collections::VecDeque, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

const MAX_QUERY_BYTES: usize = 4096;
const MAX_MATCHES: usize = 100_000;
const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;

fn valid_query(query: &str) -> bool {
    !query.is_empty() && query.len() <= MAX_QUERY_BYTES && !query.contains(['\r', '\n', '\0'])
}

/// Advance through Unicode word boundaries without allocating a second index
/// for the entire document. Separate cursors handle overlapping candidates.
struct Boundaries<'a> {
    cursor: unicode_segmentation::UWordBoundIndices<'a>,
    current: usize,
    end: usize,
}
impl<'a> Boundaries<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            cursor: text.split_word_bound_indices(),
            current: 0,
            end: text.len(),
        }
    }
    fn contains(&mut self, at: usize) -> bool {
        while self.current < at {
            self.current = self.cursor.next().map_or(self.end, |(offset, _)| offset);
        }
        self.current == at
    }
}

/// Unicode lowercase matching streams through the source with a bounded KMP
/// window. No folded copy of a potentially 8 MiB document is retained.
fn matches(
    text: &str,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
) -> (Vec<Range<usize>>, bool) {
    let mut output = Vec::new();
    let mut starts = Boundaries::new(text);
    let mut ends = Boundaries::new(text);
    let mut accept = |range: Range<usize>| {
        if output
            .last()
            .is_some_and(|previous: &Range<usize>| range.start < previous.end)
            || whole_word && !(starts.contains(range.start) && ends.contains(range.end))
        {
            return true;
        }
        if output.len() == MAX_MATCHES {
            return false;
        }
        output.push(range);
        true
    };
    if case_sensitive && !whole_word {
        for (at, value) in text.match_indices(query) {
            if !accept(at..at + value.len()) {
                return (output, true);
            }
        }
    } else {
        // Filtering a candidate for word boundaries must not discard a later
        // overlapping candidate. KMP advances one source scalar at a time.
        let needle: Vec<char> = if case_sensitive {
            query.chars().collect()
        } else {
            query.chars().flat_map(char::to_lowercase).collect()
        };
        let mut prefix = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = prefix[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        matched = 0;
        let mut window = VecDeque::with_capacity(needle.len());
        for (at, ch) in text.char_indices() {
            let end = at + ch.len_utf8();
            let mut folded = ch.to_lowercase();
            let fold_len = if case_sensitive {
                1
            } else {
                folded.clone().count()
            };
            for index in 0..fold_len {
                let fold = if case_sensitive {
                    ch
                } else {
                    folded.next().unwrap()
                };
                window.push_back((at, end, index == 0, index + 1 == fold_len));
                if window.len() > needle.len() {
                    window.pop_front();
                }
                while matched > 0 && fold != needle[matched] {
                    matched = prefix[matched - 1];
                }
                if fold == needle[matched] {
                    matched += 1;
                }
                if matched == needle.len() {
                    let first = window.front().unwrap();
                    let last = window.back().unwrap();
                    if first.2 && last.3 && !accept(first.0..last.1) {
                        return (output, true);
                    }
                    matched = prefix[matched - 1];
                }
            }
        }
    }
    (output, false)
}

#[derive(Default)]
pub(crate) struct Find {
    pub enabled: bool,
    pub query: Editor,
    pub replace_enabled: bool,
    pub replacement: Editor,
    pub total: usize,
    offsets: Vec<Range<usize>>,
    ignore_case: bool,
    whole_word: bool,
    truncated: bool,
    current: Option<(usize, usize)>,
    revisions: Option<(u64, u64)>,
}
impl Find {
    pub fn case_sensitive(&self) -> bool {
        !self.ignore_case
    }
    pub fn whole_word(&self) -> bool {
        self.whole_word
    }
    pub fn toggle_case(&mut self, editor: &mut Editor) {
        if self.composing(editor) {
            return;
        }
        self.ignore_case = !self.ignore_case;
        self.revisions = None;
        self.sync(editor);
    }
    pub fn toggle_word(&mut self, editor: &mut Editor) {
        if self.composing(editor) {
            return;
        }
        self.whole_word = !self.whole_word;
        self.revisions = None;
        self.sync(editor);
    }

    /// Seed a literal query without editing or moving the source selection.
    pub fn use_selection(&mut self, editor: &Editor) -> bool {
        let range = editor.selection();
        let Some(query) = editor.text.get(range.clone()) else {
            return false;
        };
        if !valid_query(query) {
            return false;
        }
        let (offsets, truncated) =
            matches(&editor.text, query, self.case_sensitive(), self.whole_word);
        let current = offsets
            .binary_search_by_key(&range.start, |range| range.start)
            .ok()
            .filter(|&i| offsets[i] == range);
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
        (self.offsets, self.truncated) = matches(
            &editor.text,
            &self.query.text,
            self.case_sensitive(),
            self.whole_word,
        );
        self.total = self.offsets.len();
        let selection = editor.selection();
        if select_match {
            self.select_after(editor, selection.start);
        } else if let Ok(index) = self
            .offsets
            .binary_search_by_key(&selection.start, |range| range.start)
            && self.offsets[index] == selection
        {
            self.current = Some((index, selection.start));
        }
    }

    fn select_after(&mut self, editor: &mut Editor, at: usize) {
        if self.offsets.is_empty() {
            self.current = None;
            return;
        }
        let index = self.offsets.partition_point(|range| range.start < at) % self.offsets.len();
        let range = self.offsets[index].clone();
        self.current = Some((index, range.start));
        editor.select(range);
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
                .partition_point(|range| range.start < selection.start);
            let index = before.checked_sub(1).unwrap_or(self.offsets.len() - 1);
            let range = self.offsets[index].clone();
            self.current = Some((index, range.start));
            editor.select(range);
        } else {
            self.select_after(editor, selection.end);
        }
    }

    fn composing(&self, editor: &Editor) -> bool {
        !editor.preedit.is_empty()
            || !self.query.preedit.is_empty()
            || !self.replacement.preedit.is_empty()
    }

    fn validate_replacement(&self, editor: &Editor) -> Result<(), String> {
        if self.composing(editor) {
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

    fn result_length(
        &self,
        editor: &Editor,
        count: usize,
        removed: usize,
        limit: usize,
    ) -> Result<usize, String> {
        let length = editor
            .text
            .len()
            .checked_sub(removed)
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
        let exact = self
            .offsets
            .binary_search_by_key(&selection.start, |range| range.start)
            .ok()
            .is_some_and(|index| self.offsets[index] == selection);
        if !exact {
            self.select_after(editor, selection.start);
            return Ok(false);
        }
        if editor.text[selection.clone()] == self.replacement.text {
            self.select_after(editor, selection.end);
            return Ok(false);
        }
        self.current = self
            .offsets
            .binary_search_by_key(&selection.start, |range| range.start)
            .ok()
            .map(|i| (i, selection.start));
        self.result_length(editor, 1, selection.len(), limit)?;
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
        if self.total == 0
            || self
                .offsets
                .iter()
                .all(|range| editor.text[range.clone()] == self.replacement.text)
        {
            return Ok(0);
        }
        let length = self.result_length(
            editor,
            self.total,
            self.offsets.iter().map(Range::len).sum(),
            limit,
        )?;
        let start = self.offsets[0].start;
        let end = self.offsets[self.total - 1].end;
        let replaced_len = length - (editor.text.len() - (end - start));
        let mut replacement = String::with_capacity(replaced_len);
        let mut previous = start;
        let old_cursor = editor.cursor;
        let mut mapped_cursor = old_cursor;
        let mut prior_removed = 0;
        let mut prior_inserted = 0;
        for range in &self.offsets {
            replacement.push_str(&editor.text[previous..range.start]);
            replacement.push_str(&self.replacement.text);
            previous = range.end;
            if old_cursor >= range.start {
                mapped_cursor = if old_cursor < previous {
                    range.start - prior_removed + prior_inserted + self.replacement.text.len()
                } else {
                    old_cursor - prior_removed - range.len()
                        + prior_inserted
                        + self.replacement.text.len()
                };
            }
            prior_removed += range.len();
            prior_inserted += self.replacement.text.len();
        }
        let count = self
            .offsets
            .iter()
            .filter(|range| editor.text[(*range).clone()] != self.replacement.text)
            .count();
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
        let (index, _) = self.current?;
        (self.revisions == Some((editor.revision, self.query.revision))
            && self.offsets.get(index) == Some(&editor.selection()))
        .then_some(index)
    }

    pub fn has_current_match(&self, editor: &Editor) -> bool {
        self.current_index(editor).is_some()
    }

    pub fn label(&self, editor: &Editor) -> String {
        if self.query.text.is_empty() {
            match (self.case_sensitive(), self.whole_word) {
                (true, false) => "区分大小写 · 文本查找",
                (false, false) => "忽略大小写 · 文本查找",
                (true, true) => "区分大小写 · 全字匹配",
                (false, true) => "忽略大小写 · 全字匹配",
            }
            .into()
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
    fn word_filter_keeps_later_overlapping_candidates_in_both_case_modes() {
        for case_sensitive in [true, false] {
            assert_eq!(matches("ax x x", "x x", case_sensitive, true).0, vec![3..6]);
        }
        let mut editor = Editor::new("ax x x".into());
        let mut find = Find::default();
        find.query.insert("x x");
        find.replacement.insert("ok");
        find.toggle_word(&mut editor);
        assert_eq!(editor.selection(), 3..6);
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            1
        );
        assert_eq!(editor.text, "ax ok");
    }

    #[test]
    fn insensitive_replace_all_reports_only_changed_source_ranges() {
        let mut editor = Editor::new("cat CAT Cat cat".into());
        let mut find = Find::default();
        find.query.insert("cat");
        find.replacement.insert("cat");
        find.toggle_case(&mut editor);
        assert_eq!(find.total, 4);
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            2
        );
        assert_eq!(editor.text, "cat cat cat cat");
        assert_eq!(editor.revision, 1);
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            0
        );
        assert_eq!(editor.revision, 1);
    }

    #[test]
    fn modes_refresh_ranges_without_edits_and_whole_word_uses_unicode_boundaries() {
        let mut editor = Editor::new("cat Cat cats cat_1 猫猫 café cafe\u{301}".into());
        let mut find = Find::default();
        assert!(find.case_sensitive() && !find.whole_word());
        find.query.insert("cat");
        find.sync(&mut editor);
        assert_eq!(find.total, 3);
        find.toggle_case(&mut editor);
        assert_eq!(find.total, 4);
        find.toggle_word(&mut editor);
        assert_eq!(find.total, 2);
        find.navigate(&mut editor, false);
        assert_eq!(&editor.text[editor.selection()], "Cat");
        find.toggle_case(&mut editor);
        assert_eq!(find.total, 1);
        find.query.select_all();
        find.query.insert("猫");
        find.sync(&mut editor);
        assert_eq!(find.total, 2);
        find.query.select_all();
        find.query.insert("cafe");
        find.sync(&mut editor);
        assert_eq!(find.total, 0, "combining mark belongs to the word");
        find.query.select_all();
        find.query.insert("cafe\u{301}");
        find.sync(&mut editor);
        assert_eq!(find.total, 1);
        let selected = editor.selection();
        find.query.preedit = "组词".into();
        find.toggle_case(&mut editor);
        find.toggle_word(&mut editor);
        assert!(find.case_sensitive() && find.whole_word());
        assert_eq!(editor.selection(), selected);
        assert_eq!(editor.revision, 0);
    }

    #[test]
    fn lowercase_expansion_matches_complete_scalars_and_replaces_real_byte_lengths() {
        let mut editor = Editor::new("K K k\r\nİ i\u{307}".into());
        let mut find = Find::default();
        find.query.insert("k");
        find.toggle_case(&mut editor);
        assert_eq!(find.total, 3);
        assert_eq!(editor.selection(), 0..3);
        find.replacement.insert("X");
        let before = editor.text.clone();
        assert!(find.replace_all(&mut editor, before.len() - 3).is_err());
        assert_eq!(editor.text, before);
        assert_eq!(find.replace_all(&mut editor, before.len() - 2).unwrap(), 3);
        assert_eq!(editor.text, "X X X\r\nİ i\u{307}");
        find.query.select_all();
        find.query.insert("i");
        find.sync(&mut editor);
        assert_eq!(find.total, 1, "plain i cannot match a partial İ expansion");
        assert_eq!(&editor.text[editor.selection()], "i");
        find.query.select_all();
        find.query.insert("i\u{307}");
        find.sync(&mut editor);
        assert_eq!(find.total, 2);
        assert_eq!(&editor.text[editor.selection()], "i\u{307}");
        find.navigate(&mut editor, false);
        assert_eq!(&editor.text[editor.selection()], "İ");
        assert!(
            find.replace_current(&mut editor, MAX_DOCUMENT_BYTES)
                .unwrap()
        );
        assert_eq!(editor.text, "X X X\r\nX i\u{307}");
        find.sync(&mut editor);
        assert_eq!(
            find.replace_all(&mut editor, MAX_DOCUMENT_BYTES).unwrap(),
            1
        );
        assert_eq!(editor.text, "X X X\r\nX X");
    }

    #[test]
    fn folded_stream_agrees_with_a_scalar_aligned_reference_and_keeps_nonoverlap() {
        fn reference(text: &str, query: &str, whole: bool) -> Vec<Range<usize>> {
            let needle = query
                .chars()
                .flat_map(char::to_lowercase)
                .collect::<String>();
            let bounds: Vec<_> = text
                .split_word_bound_indices()
                .map(|(at, _)| at)
                .chain(std::iter::once(text.len()))
                .collect();
            let mut ranges: Vec<Range<usize>> = Vec::new();
            for (at, _) in text.char_indices() {
                if ranges.last().is_some_and(|previous| previous.end > at) {
                    continue;
                }
                let mut folded = String::new();
                for (n, ch) in text[at..].char_indices() {
                    folded.extend(ch.to_lowercase());
                    let end = at + n + ch.len_utf8();
                    if folded == needle {
                        if !whole || bounds.contains(&at) && bounds.contains(&end) {
                            ranges.push(at..end);
                        }
                        break;
                    }
                    if !needle.starts_with(&folded) {
                        break;
                    }
                }
            }
            ranges
        }
        let alphabet = ['K', 'k', 'K', 'İ', 'i', '\u{307}', '中', 'A', 'a', '_', ' '];
        let mut seed = 9_u32;
        let mut character = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            alphabet[(seed as usize) % alphabet.len()]
        };
        for _ in 0..500 {
            let source: String = (0..24).map(|_| character()).collect();
            let query: String = (0..3).map(|_| character()).collect();
            for whole in [false, true] {
                assert_eq!(
                    matches(&source, &query, false, whole).0,
                    reference(&source, &query, whole),
                    "{source:?} {query:?}"
                );
            }
        }
    }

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
