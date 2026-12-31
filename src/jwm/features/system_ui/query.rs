//! Editing for an open, non-secret shell search. Only the query and its
//! caret are reversible. Results and actions always come from live data.

use super::{MAX_SHELL_QUERY_CHARS, SystemUiState, previous_word, wipe_secret};
use crate::backend::{api::SystemUiQueryCursor as Cursor, common_define::Mods};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

const LIMIT: usize = 32;
const PAUSE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Typing,
    Backspace,
    Delete,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum QueryMove {
    Character,
    Word,
    Edge,
}

fn next_word(query: &str) -> usize {
    let mut in_word = false;
    for (index, grapheme) in query.grapheme_indices(true) {
        if grapheme.starts_with(char::is_whitespace) {
            if in_word {
                return index;
            }
        } else {
            in_word = true;
        }
    }
    query.len()
}

fn step(query: &str, from: usize, movement: QueryMove, right: bool) -> usize {
    match (movement, right) {
        (QueryMove::Edge, true) => query.len(),
        (QueryMove::Edge, false) => 0,
        (QueryMove::Word, true) => from + next_word(&query[from..]),
        (QueryMove::Word, false) => previous_word(&query[..from]),
        (QueryMove::Character, true) => {
            from + query[from..].graphemes(true).next().map_or(0, str::len)
        }
        (QueryMove::Character, false) => query[..from]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at),
    }
}

fn selected(cursor: Cursor) -> Range<usize> {
    cursor.caret.min(cursor.anchor)..cursor.caret.max(cursor.anchor)
}

fn collapsed(at: usize) -> Cursor {
    Cursor {
        anchor: at,
        caret: at,
    }
}

// An inserted joiner or the removal of a separator can join characters
// on opposite sides of the edit. Never leave a caret inside the new cluster.
fn boundary_at_or_after(query: &str, at: usize) -> usize {
    if at == 0 || at >= query.len() || query.is_ascii() {
        return at.min(query.len());
    }
    query
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .find(|&i| i >= at)
        .unwrap_or(query.len())
}

#[derive(Clone)]
struct Saved {
    text: String,
    selection: Option<Cursor>,
}

impl Drop for Saved {
    fn drop(&mut self) {
        wipe_secret(&mut self.text);
    }
}

/// Entries before the cursor are undo targets and those after it are redo
/// targets. Swapping the live query with its neighbour avoids a second stack.
#[derive(Clone, Default)]
struct Log {
    entries: VecDeque<Saved>,
    cursor: usize,
    selection: Option<Cursor>,
    group: Option<(Group, Instant)>,
    drag_anchor: Option<usize>,
    /// One nested search can borrow history space from its caller.
    outer: Option<Arc<Log>>,
}

impl Log {
    fn checkpoint(&mut self, before: &str) {
        self.group = None;
        self.drag_anchor = None;
        self.entries.truncate(self.cursor);
        if self.entries.len() == LIMIT {
            self.entries.pop_front();
        } else if let Some(outer) = &mut self.outer
            && self.entries.len() + outer.entries.len() == LIMIT
        {
            // Keep a single panel-wide budget. Evict the oldest outer
            // undo, or its most distant redo once none remain.
            let outer = Arc::make_mut(outer);
            if outer.cursor == 0 {
                outer.entries.pop_back();
            } else {
                outer.entries.pop_front();
                outer.cursor -= 1;
            }
        }
        self.entries.push_back(Saved {
            text: before.to_owned(),
            selection: self.selection,
        });
        self.cursor = self.entries.len();
    }

    fn recent(&self, group: Group, now: Instant) -> bool {
        self.group.is_some_and(|(previous, last)| {
            previous == group && now.saturating_duration_since(last) < PAUSE
        })
    }
}

/// No allocation until the first edit. A live Hub catalog rebuild can keep
/// the same log. Render snapshots and new panels start without one.
#[derive(Default, Clone)]
pub struct QueryHistory(Option<Arc<Log>>);

impl std::fmt::Debug for QueryHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QueryHistory")
    }
}

impl QueryHistory {
    fn log(&mut self) -> &mut Log {
        Arc::make_mut(self.0.get_or_insert_with(Default::default))
    }

    pub(super) fn begin_nested_search(&mut self) -> Self {
        let Some(mut outer) = self.0.take() else {
            return Self::default();
        };
        let log = Arc::make_mut(&mut outer);
        debug_assert!(log.outer.is_none());
        log.group = None;
        log.drag_anchor = None;
        Self(Some(Arc::new(Log {
            outer: Some(outer),
            ..Default::default()
        })))
    }

    pub(super) fn resume_outer_search(&self) -> Self {
        Self(self.0.as_ref().and_then(|log| log.outer.clone()))
    }

    pub(in crate::jwm::features) fn push(&mut self, query: &mut String, ch: char) -> bool {
        self.push_at(query, ch, Instant::now())
    }

    pub(in crate::jwm::features) fn can_undo(&self) -> bool {
        self.0.as_ref().is_some_and(|log| log.cursor > 0)
    }

    pub(in crate::jwm::features) fn can_redo(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|log| log.cursor < log.entries.len())
    }

    fn cursor(&self, query: &str) -> Cursor {
        self.0
            .as_ref()
            .and_then(|log| log.selection)
            .unwrap_or_else(|| collapsed(query.len()))
    }

    fn set_cursor(&mut self, query: &str, cursor: Cursor) -> bool {
        let selection = (cursor != collapsed(query.len())).then_some(cursor);
        if self.0.as_ref().and_then(|log| log.selection) == selection {
            return false;
        }
        let log = self.log();
        log.selection = selection;
        log.group = None;
        true
    }

    // The shell tracks whole-field selection separately. Record it just
    // before an edit so Undo restores the range just like a drag.
    fn select_all(&mut self, query: &str) {
        self.set_cursor(
            query,
            Cursor {
                anchor: 0,
                caret: query.len(),
            },
        );
    }

    fn navigate(
        &mut self,
        query: &str,
        movement: QueryMove,
        right: bool,
        extend: bool,
        all: bool,
    ) -> bool {
        let old = if all {
            Cursor {
                anchor: 0,
                caret: query.len(),
            }
        } else {
            self.cursor(query)
        };
        let span = selected(old);
        let at = if !extend && !span.is_empty() && matches!(movement, QueryMove::Character) {
            if right { span.end } else { span.start }
        } else {
            step(query, old.caret, movement, right)
        };
        let cursor = Cursor {
            anchor: if extend { old.anchor } else { at },
            caret: at,
        };
        self.set_cursor(query, cursor) || all
    }

    fn push_at(&mut self, query: &mut String, ch: char, now: Instant) -> bool {
        let cursor = self.cursor(query);
        let range = selected(cursor);
        if ch.is_control() || (range.is_empty() && query.chars().count() >= MAX_SHELL_QUERY_CHARS) {
            return false;
        }
        let start = range.start;
        let log = self.log();
        let same_word = ch.is_whitespace() || !query[..start].ends_with(char::is_whitespace);
        let mut grouped = range.is_empty() && same_word && log.recent(Group::Typing, now);
        // Long pauses while composing a single character still form one edit.
        if !grouped
            && range.is_empty()
            && matches!(log.group, Some((Group::Typing, _)))
            && !ch.is_ascii()
        {
            let mut prefix = query[..start].to_owned();
            prefix.push(ch);
            grouped = prefix
                .grapheme_indices(true)
                .next_back()
                .is_some_and(|(i, _)| i < start);
        }
        if !grouped {
            log.checkpoint(query);
        }
        query.replace_range(range, ch.encode_utf8(&mut [0; 4]));
        let at = boundary_at_or_after(query, start + ch.len_utf8());
        log.selection = (at < query.len()).then(|| collapsed(at));
        log.group = Some((Group::Typing, now));
        true
    }

    fn erase(&mut self, query: &mut String, right: bool, word: bool) -> bool {
        let cursor = self.cursor(query);
        let mut span = selected(cursor);
        let single = span.is_empty() && !word;
        if span.is_empty() {
            let movement = if word {
                QueryMove::Word
            } else {
                QueryMove::Character
            };
            let at = step(query, cursor.caret, movement, right);
            span = cursor.caret.min(at)..cursor.caret.max(at);
        }
        if span.is_empty() {
            return false;
        }
        let now = Instant::now();
        let group = if right {
            Group::Delete
        } else {
            Group::Backspace
        };
        let log = self.log();
        if !single || !log.recent(group, now) {
            log.checkpoint(query);
        }
        let at = span.start;
        query.replace_range(span, "");
        let at = boundary_at_or_after(query, at);
        log.selection = (at < query.len()).then(|| collapsed(at));
        log.group = single.then_some((group, now));
        true
    }

    pub(in crate::jwm::features) fn backspace(&mut self, query: &mut String) -> bool {
        self.erase(query, false, false)
    }

    pub(in crate::jwm::features) fn delete_word(&mut self, query: &mut String) -> bool {
        self.erase(query, false, true)
    }

    pub(in crate::jwm::features) fn clear(&mut self, query: &mut String) -> bool {
        if query.is_empty() {
            return false;
        }
        let log = self.log();
        log.checkpoint(query);
        log.selection = None;
        query.clear();
        true
    }

    /// Only accepted scope changes and completions reach here. Refused changes
    /// and shortcuts at the length limit must leave the redo branch intact.
    pub(super) fn replace(&mut self, query: &mut String, next: String) {
        debug_assert!(next.chars().count() <= MAX_SHELL_QUERY_CHARS);
        let log = self.log();
        log.checkpoint(query);
        log.selection = None;
        *query = next;
    }

    pub(in crate::jwm::features) fn revise(
        &mut self,
        query: &mut String,
        revision: QueryRevision,
    ) -> bool {
        if let QueryRevision::Delete { word } = revision {
            return self.erase(query, true, word);
        }
        if let QueryRevision::Replace(ch) = revision {
            if ch.is_control() {
                return false;
            }
            self.select_all(query);
            return self.push(query, ch);
        }
        let Some(log) = self.0.as_mut() else {
            return false;
        };
        let log = Arc::make_mut(log);
        log.group = None;
        log.drag_anchor = None;
        let index = match revision {
            QueryRevision::Undo if log.cursor != 0 => {
                log.cursor -= 1;
                log.cursor
            }
            QueryRevision::Redo if log.cursor < log.entries.len() => {
                log.cursor += 1;
                log.cursor - 1
            }
            _ => return false,
        };
        let entry = &mut log.entries[index];
        std::mem::swap(query, &mut entry.text);
        std::mem::swap(&mut log.selection, &mut entry.selection);
        true
    }
}

#[derive(Clone, Copy)]
pub(crate) enum QueryRevision {
    Replace(char),
    Delete { word: bool },
    Undo,
    Redo,
}

impl SystemUiState {
    pub(super) fn query_editor(&mut self) -> Option<(&mut String, &mut QueryHistory)> {
        // Use the same admission rule as the visible search field. In
        // particular a password, PIN or confirmation never owns a log.
        self.search_query()?;
        match self {
            Self::Launcher {
                query,
                query_history,
                ..
            }
            | Self::Info {
                query,
                query_history,
                ..
            }
            | Self::ListPanel {
                query,
                query_history,
                ..
            } => Some((query, query_history)),
            Self::ControlCenter {
                search: Some(search),
                ..
            } => Some((&mut search.query, &mut search.query_history)),
            _ => None,
        }
    }

    fn search_log(&self) -> Option<&Log> {
        self.search_query()?;
        let history = match self {
            Self::Launcher { query_history, .. }
            | Self::Info { query_history, .. }
            | Self::ListPanel { query_history, .. } => query_history,
            Self::ControlCenter {
                search: Some(search),
                ..
            } => &search.query_history,
            _ => return None,
        };
        history.0.as_deref()
    }

    pub(crate) fn search_cursor(&self) -> Option<Cursor> {
        self.search_log()?.selection
    }

    /// Read the user's original selected text. Search admission excludes
    /// passwords and confirmation prompts before any selection is exposed.
    pub(crate) fn selected_search_text(&self, all: bool) -> Option<&str> {
        let query = self.search_query()?;
        if all {
            return (!query.is_empty()).then_some(query);
        }
        let text = query.get(selected(self.search_cursor()?))?;
        (!text.is_empty()).then_some(text)
    }

    /// Clipboard review has its own marked rows. A preview footer can
    /// retain a query selection while its action button has focus.
    pub(crate) fn copyable_search_text(&self, all: bool) -> Option<&str> {
        if self.is_clipboard_picker() || self.preview_focus().is_some() {
            return None;
        }
        self.selected_search_text(all)
    }

    // Only the query owns a drag. A fresh panel, prompt, catalog snapshot
    // or history revision must never inherit the held pointer.
    pub(crate) fn query_drag_anchor(&self) -> Option<usize> {
        self.search_log()?.drag_anchor
    }

    pub(crate) fn end_query_drag(&mut self) {
        if self.query_drag_anchor().is_some()
            && let Some((_, history)) = self.query_editor()
        {
            history.log().drag_anchor = None;
        }
    }

    /// Keep single-click replacement. A second click, Ctrl+click or drag
    /// targets individual letters. Ignore stale positions inside a cluster.
    pub(crate) fn press_search_cursor(
        &mut self,
        byte: usize,
        mods: Mods,
        all: bool,
    ) -> Option<bool> {
        let (query, history) = self.query_editor()?;
        if query.is_empty() || boundary_at_or_after(query, byte) != byte {
            return None;
        }
        let anchor = if mods.contains(Mods::SHIFT) {
            if all { 0 } else { history.cursor(query).anchor }
        } else {
            byte
        };
        let log = history.log();
        log.drag_anchor = Some(anchor);
        log.group = None;
        let select_all = !all && !mods.intersects(Mods::SHIFT | Mods::CONTROL);
        let cursor = if select_all {
            collapsed(query.len())
        } else {
            Cursor {
                anchor,
                caret: byte,
            }
        };
        history.set_cursor(query, cursor);
        Some(select_all)
    }

    pub(crate) fn drag_search_cursor(&mut self, byte: usize, all: bool) -> bool {
        let Some(anchor) = self.query_drag_anchor() else {
            return false;
        };
        let Some((query, history)) = self.query_editor() else {
            return false;
        };
        if (all && anchor == byte) || boundary_at_or_after(query, byte) != byte {
            return false;
        }
        history.set_cursor(
            query,
            Cursor {
                anchor,
                caret: byte,
            },
        ) || all
    }

    pub(crate) fn reset_search_cursor(&mut self) {
        if let Some((query, history)) = self.query_editor() {
            history.set_cursor(query, collapsed(query.len()));
        }
    }

    pub(crate) fn select_search_query(&mut self) {
        if let Some((query, history)) = self.query_editor() {
            history.select_all(query);
        }
    }

    pub(crate) fn move_search_cursor(
        &mut self,
        movement: QueryMove,
        right: bool,
        extend: bool,
        all: bool,
    ) -> bool {
        self.query_editor()
            .is_some_and(|(query, history)| history.navigate(query, movement, right, extend, all))
    }

    pub(crate) fn revise_search_query(
        &mut self,
        revision: QueryRevision,
        clipboard: &crate::jwm::features::ClipboardHistory,
        notices: &crate::jwm::features::NotificationCenter,
    ) -> bool {
        let Some((query, history)) = self.query_editor() else {
            return false;
        };
        if !history.revise(query, revision) {
            return false;
        }
        self.resume_keyboard_viewport();
        if self.is_clipboard_picker() {
            self.rebuild_clipboard_rows(clipboard, super::ClipboardRefresh::Edit);
        } else if self.searching_notifications() {
            self.rebuild_notification_rows(
                notices,
                super::super::notifications::now_unix_ms(),
                false,
            );
        } else {
            self.refresh_search_after_edit();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::{ClipboardHistory, NotificationCenter};
    use QueryRevision::{Redo, Replace, Undo};

    #[test]
    fn typing_groups_words_and_pauses_but_never_splits_a_grapheme() {
        let mut history = QueryHistory::default();
        let mut query = String::new();
        let mut now = Instant::now();
        for ch in "one　中文".chars() {
            assert!(history.push_at(&mut query, ch, now));
        }
        for ch in "👩🏽‍💻".chars() {
            now += PAUSE;
            assert!(history.push_at(&mut query, ch, now));
        }
        for expected in ["one　中文", "one　", ""] {
            assert!(history.revise(&mut query, Undo));
            assert_eq!(query, expected);
        }
        assert!(!history.revise(&mut query, Undo));
        assert!(!history.backspace(&mut query));
        assert!(!history.push(&mut query, '\n'));
        for expected in ["one　", "one　中文", "one　中文👩🏽‍💻"] {
            assert!(history.revise(&mut query, Redo));
            assert_eq!(query, expected);
        }
        assert!(!history.revise(&mut query, Redo));
    }

    #[test]
    fn replacement_is_atomic_and_a_new_edit_discards_redo() {
        let mut history = QueryHistory::default();
        let mut query = "before".to_owned();
        assert!(history.revise(&mut query, Replace('新')));
        assert!(history.push(&mut query, '字'));
        assert!(history.revise(&mut query, Undo));
        assert_eq!(query, "before");
        assert_eq!(selected(history.cursor(&query)), 0..query.len());
        assert!(history.revise(&mut query, Redo));
        assert_eq!(query, "新字");
        assert_eq!(history.cursor(&query), collapsed(query.len()));
        assert!(history.backspace(&mut query));
        assert!(history.backspace(&mut query));
        assert!(history.revise(&mut query, Undo));
        assert_eq!(query, "新字");
        history.delete_word(&mut query);
        assert!(!history.revise(&mut query, Redo));
        assert!(history.revise(&mut query, Undo));
        assert_eq!(query, "新字");
    }

    #[test]
    fn editing_again_after_undo_replaces_the_whole_original_selection() {
        let mut history = QueryHistory::default();
        let mut query = "曲👩🏽‍💻".to_owned();
        assert!(history.revise(&mut query, Replace('x')));
        assert!(history.revise(&mut query, Undo));
        assert!(!history.revise(&mut query, Replace('\n')));
        assert!(history.can_redo());
        assert!(history.push(&mut query, '新'));
        assert_eq!(query, "新");
        assert!(!history.can_redo());
        assert!(history.revise(&mut query, Undo));
        assert_eq!(query, "曲👩🏽‍💻");
        assert_eq!(selected(history.cursor(&query)), 0..query.len());
    }

    #[test]
    fn directional_selection_survives_undo_and_grouped_insertion_in_the_middle() {
        let mut history = QueryHistory::default();
        let mut query = "中e\u{301}👩🏽‍💻🇨🇳!".to_owned();
        assert!(history.navigate(&query, QueryMove::Character, false, false, false));
        let end = query.len() - 1;
        for _ in 0..3 {
            assert!(history.navigate(&query, QueryMove::Character, false, true, false));
        }
        let selection = Cursor {
            anchor: end,
            caret: "中".len(),
        };
        assert_eq!(history.cursor(&query), selection);
        assert!(history.push(&mut query, '文'));
        assert!(history.push(&mut query, '字'));
        assert_eq!(query, "中文字!");
        assert_eq!(history.cursor(&query), collapsed("中文字".len()));
        assert!(history.revise(&mut query, Undo));
        assert_eq!(query, "中e\u{301}👩🏽‍💻🇨🇳!");
        assert_eq!(history.cursor(&query), selection);
        assert!(history.navigate(&query, QueryMove::Character, true, false, false));
        assert_eq!(history.cursor(&query), collapsed(end));
        assert!(history.revise(&mut query, Redo));
        assert_eq!(history.cursor(&query), collapsed("中文字".len()));
        assert!(history.erase(&mut query, true, false));
        assert_eq!(query, "中文字");
    }

    #[test]
    fn words_respect_unicode_space_and_forward_delete_stops_at_the_next_boundary() {
        let mut history = QueryHistory::default();
        let mut query = "  path/to　\u{301}中文　 test ".to_owned();
        assert!(history.navigate(&query, QueryMove::Edge, false, false, false));
        assert!(!history.backspace(&mut query));
        assert!(!history.delete_word(&mut query));
        assert!(history.navigate(&query, QueryMove::Word, true, false, false));
        assert_eq!(history.cursor(&query).caret, "  path/to".len());
        assert!(history.erase(&mut query, true, true));
        assert_eq!(query, "  path/to　 test ");
        assert!(history.delete_word(&mut query));
        assert_eq!(query, "  　 test ");
        assert_eq!(history.cursor(&query), collapsed(2));
        assert!(history.revise(&mut query, Undo));
        assert_eq!(history.cursor(&query), collapsed("  path/to".len()));
        assert!(history.navigate(&query, QueryMove::Word, false, true, false));
        assert!(history.erase(&mut query, true, false));
        assert_eq!(query, "  　 test ");
        assert!(!history.revise(&mut query, Redo));
    }

    #[test]
    fn joining_graphemes_across_an_edit_never_leaves_an_interior_caret() {
        let mut history = QueryHistory::default();
        let mut query = "👩💻!".to_owned();
        history.set_cursor(&query, collapsed("👩".len()));
        assert!(history.push(&mut query, '\u{200d}'));
        assert_eq!(history.cursor(&query), collapsed("👩‍💻".len()));
        assert!(history.backspace(&mut query));
        assert_eq!(query, "!");
        let mut query = "🇦-🇧!".to_owned();
        history.set_cursor(&query, collapsed("🇦".len()));
        assert!(history.erase(&mut query, true, false));
        assert_eq!(history.cursor(&query), collapsed("🇦🇧".len()));
        assert!(history.backspace(&mut query));
        assert_eq!(query, "!");
    }

    #[test]
    fn length_cap_allows_replacement_and_refusals_do_not_truncate_redo() {
        let mut history = QueryHistory::default();
        let mut query = "中".repeat(MAX_SHELL_QUERY_CHARS);
        assert!(!history.push(&mut query, 'a'));
        assert!(history.0.is_none());
        assert!(history.navigate(&query, QueryMove::Character, false, true, false));
        let selection = history.cursor(&query);
        assert!(!history.push(&mut query, '\r'));
        assert_eq!(history.cursor(&query), selection);
        assert!(history.push(&mut query, 'a'));
        assert_eq!(query.chars().count(), MAX_SHELL_QUERY_CHARS);
        assert!(history.revise(&mut query, Undo));
        assert_eq!(history.cursor(&query), selection);
        history.navigate(&query, QueryMove::Edge, true, false, false);
        assert!(!history.push(&mut query, 'b'));
        assert!(!history.erase(&mut query, true, false));
        assert!(history.revise(&mut query, Redo));
        assert!(query.ends_with('a'));
    }

    #[test]
    fn bounded_undo_and_redo_share_a_single_limit() {
        let mut history = QueryHistory::default();
        let mut query = String::new();
        for i in 1..=LIMIT * 2 {
            history.replace(&mut query, format!("apps:{i}"));
        }
        for i in (LIMIT..LIMIT * 2).rev() {
            assert!(history.revise(&mut query, Undo));
            assert_eq!(query, format!("apps:{i}"));
        }
        assert!(!history.revise(&mut query, Undo));
        for _ in 0..LIMIT {
            assert!(history.revise(&mut query, Redo));
        }
        assert!(!history.revise(&mut query, Redo));
        assert_eq!(query, format!("apps:{}", LIMIT * 2));
    }

    #[test]
    fn sender_search_borrows_space_without_replaying_the_outer_history() {
        let mut history = QueryHistory::default();
        let mut query = String::new();
        for i in 1..=LIMIT {
            history.replace(&mut query, i.to_string());
        }
        for _ in 2..LIMIT {
            assert!(history.revise(&mut query, Undo));
        }
        assert_eq!(query, "2");
        let mut inner = history.begin_nested_search();
        let mut filter = String::new();
        assert!(!inner.revise(&mut filter, Undo));
        assert!(!inner.revise(&mut filter, Redo));
        for i in 1..=3 {
            inner.replace(&mut filter, format!("inner {i}"));
        }
        assert!(inner.revise(&mut filter, Undo));
        inner.replace(&mut filter, "changed".into());
        let log = inner.0.as_ref().unwrap();
        assert_eq!(
            log.entries.len() + log.outer.as_ref().unwrap().entries.len(),
            LIMIT
        );
        let mut restored = inner.resume_outer_search();
        assert!(!restored.revise(&mut query, Undo));
        for i in 3..LIMIT {
            assert!(restored.revise(&mut query, Redo));
            assert_eq!(query, i.to_string());
        }
        assert!(!restored.revise(&mut query, Redo));
        for i in 0..=LIMIT {
            inner.replace(&mut filter, format!("later {i}"));
        }
        assert_eq!(inner.0.as_ref().unwrap().entries.len(), LIMIT);
        let outer = inner.resume_outer_search();
        assert!(!outer.can_undo() && !outer.can_redo());
    }

    #[test]
    fn sender_snapshots_drop_both_edit_logs_and_pending_input() {
        use crate::jwm::features::{
            notifications::NotificationRequest, system_ui::NotificationEdit,
        };

        let mut center = NotificationCenter::new();
        let id = center.push(
            &NotificationRequest {
                app: "Files".into(),
                summary: "Ready".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        let mut panel = SystemUiState::notification_center(&center, 1_000);
        panel.edit_notification_query(&center, NotificationEdit::Search(""));
        panel.edit_notification_query(&center, NotificationEdit::Type('r'));
        assert_eq!(
            panel.press_search_cursor(0, Mods::CONTROL, false),
            Some(false)
        );
        panel.enter_notice_scope(&center, id);
        let inner = panel.query_editor().unwrap().1.0.as_ref().unwrap();
        let outer = inner.outer.as_ref().unwrap();
        assert!(outer.group.is_none());
        assert!(outer.drag_anchor.is_none());
        let inner_log = Arc::downgrade(inner);
        let outer_log = Arc::downgrade(outer);
        let mut snapshot = panel.clone();
        assert!(snapshot.search_log().is_none());
        panel.cancel();
        assert!(inner_log.upgrade().is_none() && outer_log.upgrade().is_none());
        snapshot.edit_notification_query(&center, NotificationEdit::Cancel);
        assert_eq!(snapshot.search_query(), Some("r"));
        assert!(snapshot.search_log().is_none());
    }

    #[test]
    fn old_search_text_stays_out_of_debug_snapshots_and_new_panels() {
        let clipboard = ClipboardHistory::new();
        let notices = NotificationCenter::new();
        let mut panel = SystemUiState::clipboard_picker(&clipboard);
        for ch in "sensitive-search".chars() {
            panel.push_clipboard_query(ch, &clipboard);
        }
        panel.clear_clipboard_query(&clipboard);
        assert!(!format!("{panel:?}").contains("sensitive-search"));
        let mut snapshot = panel.clone();
        assert!(!snapshot.revise_search_query(Undo, &clipboard, &notices));
        assert!(panel.revise_search_query(Undo, &clipboard, &notices));
        assert_eq!(panel.search_query(), Some("sensitive-search"));
        panel.cancel();
        assert!(!panel.revise_search_query(Redo, &clipboard, &notices));
        panel = SystemUiState::clipboard_picker(&clipboard);
        assert!(!panel.revise_search_query(Undo, &clipboard, &notices));
        assert_eq!(panel.search_query(), Some(""));
    }

    #[test]
    fn selected_search_text_preserves_original_graphemes_and_excludes_secrets() {
        let clipboard = ClipboardHistory::new();
        let mut panel = SystemUiState::clipboard_picker(&clipboard);
        for ch in "Cafe\u{301}👩🏽‍💻".chars() {
            panel.push_clipboard_query(ch, &clipboard);
        }
        assert_eq!(panel.selected_search_text(false), None);
        assert_eq!(panel.selected_search_text(true), Some("Cafe\u{301}👩🏽‍💻"));
        assert!(panel.move_search_cursor(QueryMove::Character, false, true, false));
        assert_eq!(panel.selected_search_text(false), Some("👩🏽‍💻"));
        assert!(panel.move_search_cursor(QueryMove::Character, false, true, false));
        assert_eq!(panel.selected_search_text(false), Some("e\u{301}👩🏽‍💻"));
        panel = SystemUiState::lock();
        panel.push_char('x');
        assert_eq!(panel.selected_search_text(true), None);
        assert_eq!(panel.selected_search_text(false), None);
    }
}
