//! Edit history for an open, non-secret shell search. Only text goes into
//! the history. Results, selections and actions always come from live data.

use super::{
    MAX_SHELL_QUERY_CHARS, SystemUiState, delete_last_query_word, pop_shell_query,
    push_shell_query, wipe_secret,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

const LIMIT: usize = 32;
const PAUSE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Typing,
    Backspace,
}

#[derive(Clone)]
struct Saved(String);

impl Drop for Saved {
    fn drop(&mut self) {
        wipe_secret(&mut self.0);
    }
}

/// Entries before the cursor are undo targets and those after it are redo
/// targets. Swapping the live query with its neighbour avoids a second stack.
#[derive(Clone, Default)]
struct Log {
    entries: VecDeque<Saved>,
    cursor: usize,
    group: Option<(Group, Instant)>,
}

impl Log {
    fn checkpoint(&mut self, before: &str) {
        self.group = None;
        self.entries.truncate(self.cursor);
        if self.entries.len() == LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back(Saved(before.to_owned()));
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

    pub(super) fn push(&mut self, query: &mut String, ch: char) -> bool {
        self.push_at(query, ch, Instant::now())
    }

    fn push_at(&mut self, query: &mut String, ch: char, now: Instant) -> bool {
        let end = query.len();
        if ch.is_control() || !push_shell_query(query, ch) {
            return false;
        }
        let before = &query[..end];
        let log = self.log();
        let same_word = ch.is_whitespace() || !before.ends_with(char::is_whitespace);
        // A pause inside an accent or emoji sequence must not split that
        // character across two undo steps.
        let grouped = same_word && log.recent(Group::Typing, now)
            || matches!(log.group, Some((Group::Typing, _)))
                && query
                    .grapheme_indices(true)
                    .next_back()
                    .is_some_and(|(i, _)| i < end);
        if !grouped {
            log.checkpoint(before);
        }
        log.group = Some((Group::Typing, now));
        true
    }

    pub(super) fn backspace(&mut self, query: &mut String) -> bool {
        if query.is_empty() {
            return false;
        }
        let now = Instant::now();
        let log = self.log();
        if !log.recent(Group::Backspace, now) {
            log.checkpoint(query);
        }
        log.group = Some((Group::Backspace, now));
        pop_shell_query(query)
    }

    pub(super) fn delete_word(&mut self, query: &mut String) {
        if !query.is_empty() {
            self.log().checkpoint(query);
            delete_last_query_word(query);
        }
    }

    pub(super) fn clear(&mut self, query: &mut String) -> bool {
        if query.is_empty() {
            return false;
        }
        self.log().checkpoint(query);
        query.clear();
        true
    }

    /// Only accepted scope changes reach here. Refused changes and repeated
    /// shortcuts at the length limit must leave the redo branch intact.
    pub(super) fn set_scope(&mut self, query: &mut String, next: String) {
        debug_assert!(next.chars().count() <= MAX_SHELL_QUERY_CHARS);
        self.log().checkpoint(query);
        *query = next;
    }

    fn revise(&mut self, query: &mut String, revision: QueryRevision) -> bool {
        if let QueryRevision::Replace(ch) = revision {
            if ch.is_control() {
                return false;
            }
            // Replacement and the word typed after it form a single edit.
            if query.is_empty() {
                return self.push(query, ch);
            }
            self.clear(query);
            query.push(ch);
            self.log().group = Some((Group::Typing, Instant::now()));
            return true;
        }
        let Some(log) = self.0.as_mut() else {
            return false;
        };
        let log = Arc::make_mut(log);
        log.group = None;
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
        std::mem::swap(query, &mut log.entries[index].0);
        true
    }
}

#[derive(Clone, Copy)]
pub(crate) enum QueryRevision {
    Replace(char),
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
            self.rebuild_clipboard_rows(clipboard, false);
        } else if self.searching_notifications() {
            self.rebuild_notification_rows(
                notices,
                super::super::notifications::now_unix_ms(),
                false,
            );
        } else {
            self.refresh_matches();
            self.select_exact_sky_destination();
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
        assert!(history.revise(&mut query, Redo));
        assert_eq!(query, "新字");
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
    fn bounded_undo_and_redo_share_a_single_limit() {
        let mut history = QueryHistory::default();
        let mut query = String::new();
        for i in 1..=LIMIT * 2 {
            history.set_scope(&mut query, format!("apps:{i}"));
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
}
