//! Ordered picks for one clipboard panel. Only stable history IDs survive a
//! redraw. Resolve the originals again when the user explicitly copies them.
use super::{ClipboardAction, ClipboardEntry, ClipboardHistory, ClipboardPreview, MAX_TEXT_BYTES};
use crate::backend::api::{ClipboardOrder, ClipboardSeparator, MoveDirection, PickerDetail};

const MISSING: &str = "A selected copy is no longer available";
const LIMIT: &str = "Selection too large · 256 KiB maximum";

#[derive(Debug, Clone, Default)]
pub struct ClipboardSelection {
    ids: Vec<u64>,
    revision: u64,
    separator: ClipboardSeparator,
}

fn text(history: &ClipboardHistory, id: u64) -> Result<&str, &'static str> {
    match history.entry_by_id(id) {
        Some(ClipboardEntry::Text { text, .. }) => Ok(text),
        Some(ClipboardEntry::Png { .. }) => Err("Select text only · Images cannot be combined"),
        None => Err(MISSING),
    }
}

impl ClipboardSelection {
    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn separator(&self) -> ClipboardSeparator {
        self.separator
    }

    pub(crate) fn set_separator(
        &mut self,
        separator: ClipboardSeparator,
        history: &ClipboardHistory,
    ) -> Result<(), &'static str> {
        if self.separator != separator {
            // A longer separator may put an otherwise valid copy over budget.
            // Keep the last working choice and its button revision on failure.
            self.bytes(history, separator)?;
            self.separator = separator;
            self.changed();
        }
        Ok(())
    }

    pub(crate) fn number(&self, id: u64) -> Option<usize> {
        self.ids.iter().position(|item| *item == id).map(|i| i + 1)
    }

    pub(crate) fn order(&self, id: u64) -> Option<ClipboardOrder> {
        let index = self.ids.iter().position(|item| *item == id)?;
        (self.len() > 1).then_some(ClipboardOrder {
            id,
            index,
            count: self.len(),
        })
    }

    pub(crate) fn move_mark(&mut self, id: u64, direction: MoveDirection) -> bool {
        let Some(order) = self.order(id) else {
            return false;
        };
        let Some(next) = direction.neighbor(order.index, order.count) else {
            return false;
        };
        self.ids.swap(order.index, next);
        self.changed();
        true
    }

    /// Reverse the whole selection, including marks outside the current
    /// filter. A new revision invalidates held Copy and Move buttons.
    pub(crate) fn reverse(&mut self) -> bool {
        if self.len() < 2 {
            return false;
        }
        self.ids.reverse();
        self.changed();
        true
    }

    fn changed(&mut self) {
        if self.ids.is_empty() {
            self.separator = ClipboardSeparator::default();
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn clear(&mut self) {
        self.ids.clear();
        self.changed();
    }

    pub(crate) fn refresh(&mut self, history: &ClipboardHistory) {
        let before = self.len();
        self.ids.retain(|&id| text(history, id).is_ok());
        if self.len() != before {
            self.changed();
        }
    }

    pub(crate) fn toggle(
        &mut self,
        id: u64,
        history: &ClipboardHistory,
    ) -> Result<(), &'static str> {
        if let Some(n) = self.number(id) {
            self.ids.remove(n - 1);
        } else {
            let next = text(history, id)?;
            let extra = usize::from(!self.ids.is_empty()) * self.separator.text().len();
            if self.bytes(history, self.separator)? + extra + next.len() > MAX_TEXT_BYTES {
                return Err(LIMIT);
            }
            self.ids.push(id);
        }
        self.changed();
        Ok(())
    }

    /// Append the filtered rows in picker order. Stage only stable IDs so a
    /// stale row or an oversized join cannot leave a partially applied batch.
    pub(crate) fn mark_all_text(
        &mut self,
        ids: impl Iterator<Item = Option<u64>>,
        history: &ClipboardHistory,
    ) -> Result<(), &'static str> {
        let mut next = self.clone();
        let mut has_text = false;
        for id in ids {
            let id = id.ok_or(MISSING)?;
            match history.entry_by_id(id).ok_or(MISSING)? {
                ClipboardEntry::Png { .. } => continue,
                ClipboardEntry::Text { .. } => has_text = true,
            }
            if next.number(id).is_none() {
                next.ids.push(id);
            }
        }
        if !has_text {
            return Err("No matching text copies");
        }
        if next.len() != self.len() {
            next.bytes(history, self.separator)?;
            self.ids = next.ids;
            self.changed();
        }
        Ok(())
    }

    fn bytes(
        &self,
        history: &ClipboardHistory,
        separator: ClipboardSeparator,
    ) -> Result<usize, &'static str> {
        let separators = self.len().saturating_sub(1) * separator.text().len();
        self.ids.iter().try_fold(separators, |total, &id| {
            let bytes = total + text(history, id)?.len();
            if bytes > MAX_TEXT_BYTES {
                Err(LIMIT)
            } else {
                Ok(bytes)
            }
        })
    }

    pub(crate) fn joined(&self, history: &ClipboardHistory) -> Result<String, &'static str> {
        if self.ids.is_empty() {
            return Err(MISSING);
        }
        let mut joined = String::with_capacity(self.bytes(history, self.separator)?);
        for (i, &id) in self.ids.iter().enumerate() {
            if i > 0 {
                joined.push_str(self.separator.text());
            }
            joined.push_str(text(history, id)?);
        }
        Ok(joined)
    }

    pub(crate) fn detail(
        &self,
        history: &ClipboardHistory,
        selected: Option<u64>,
    ) -> Option<PickerDetail> {
        let bytes = self.bytes(history, self.separator).ok()?;
        // Keep the detail bounded even for a full history. Never repeat
        // query strings or credentials from links hidden by a later filter.
        let mut lines = Vec::new();
        for &id in self.ids.iter().take(12) {
            let raw = text(history, id).ok()?;
            let excerpt = if super::web_link(raw) {
                super::link::Link::parse(raw)
                    .and_then(|link| link.copy(ClipboardAction::Host))
                    .unwrap_or_else(|| "Web link".into())
            } else {
                super::preview_chars(raw.chars().filter(|&c| !super::directional_control(c)))
            };
            lines.push(if excerpt.is_empty() {
                "…".into()
            } else {
                excerpt
            });
        }
        if self.len() > lines.len() {
            lines.push("…".into());
        }
        Some(PickerDetail {
            category: if self.separator == ClipboardSeparator::Lines {
                "Copy order"
            } else {
                "Preview"
            },
            caption: format!(
                "{} selected · {}",
                self.len(),
                super::format_byte_size(bytes)
            ),
            title: String::new(),
            body: lines.join(self.separator.text()),
            clipboard: Some(Box::new(ClipboardPreview {
                id: self.revision,
                order: selected.and_then(|id| self.order(id)),
                swatch: None,
                cleaned_link: None,
                actions: [
                    Some((
                        ClipboardAction::CopyMarked(self.separator),
                        match self.separator {
                            ClipboardSeparator::Lines => "New lines",
                            ClipboardSeparator::Space => "Spaces",
                            ClipboardSeparator::Comma => "Commas and spaces",
                        }
                        .into(),
                    )),
                    None,
                    None,
                ],
                shortcuts: [false; 3],
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_marks_use_full_originals_and_fail_closed_when_a_copy_is_missing() {
        let mut history = ClipboardHistory::new();
        let long = "剪贴板".repeat(100);
        let secret_link = "https://example.org/notes?token=private";
        for data in [long.as_str(), "one\r\n  two ", secret_link] {
            assert!(history.record(data, 1));
        }
        let ids: Vec<_> = history.picker_entries().map(|(_, copy)| copy.id).collect();
        let mut selection = ClipboardSelection::default();
        for &id in &[ids[1], ids[0], ids[2]] {
            selection.toggle(id, &history).unwrap();
        }
        let detail = selection.detail(&history, None).unwrap();
        assert_eq!(detail.body.lines().count(), 3);
        assert!(!detail.body.contains("private"));
        let expected = format!("one\r\n  two \n{secret_link}\n{long}");
        assert_eq!(selection.joined(&history).unwrap(), expected);
        assert!(history.record(&long, 2));
        history.toggle_pin(0).unwrap();
        selection.refresh(&history);
        assert_eq!(selection.joined(&history).unwrap(), expected);
        assert!(history.remove(1));
        assert!(selection.joined(&history).is_err());
        selection.refresh(&history);
        assert_eq!(
            selection.joined(&history).unwrap(),
            format!("one\r\n  two \n{long}")
        );
        selection.toggle(ids[1], &history).unwrap();
        assert_eq!(selection.number(ids[2]), Some(1));
        history.clear();
        selection.refresh(&history);
        assert_eq!(selection.len(), 0);
        assert!(selection.joined(&history).is_err());
    }

    #[test]
    fn changing_separator_only_affects_boundaries_and_resets_at_the_last_mark() {
        let mut history = ClipboardHistory::new();
        for text in ["  Red ", "Blue\r\nSky", "https://example.org/?private"] {
            assert!(history.record(text, 1));
        }
        let ids: Vec<_> = history.picker_entries().map(|(_, copy)| copy.id).collect();
        let mut selection = ClipboardSelection::default();
        for &id in ids.iter().rev() {
            selection.toggle(id, &history).unwrap();
        }
        selection
            .set_separator(ClipboardSeparator::Space, &history)
            .unwrap();
        assert_eq!(
            selection.joined(&history).unwrap(),
            "  Red  Blue\r\nSky https://example.org/?private"
        );
        let revision = selection.revision();
        selection
            .set_separator(ClipboardSeparator::Comma, &history)
            .unwrap();
        assert_ne!(revision, selection.revision());
        assert_eq!(
            selection.joined(&history).unwrap(),
            "  Red , Blue\r\nSky, https://example.org/?private"
        );
        let detail = selection.detail(&history, None).unwrap();
        assert!(detail.body.contains(", "));
        assert!(!detail.body.contains("private"));
        for id in ids {
            selection.toggle(id, &history).unwrap();
        }
        assert_eq!(selection.separator(), ClipboardSeparator::Lines);
    }

    #[test]
    fn moving_a_mark_keeps_the_history_and_separator_and_invalidates_the_old_preview() {
        let mut history = ClipboardHistory::new();
        for value in ["Tokyo", "Paris", "Lima"] {
            assert!(history.record(value, 1));
        }
        let ids: Vec<_> = history.picker_entries().map(|(_, copy)| copy.id).collect();
        let mut marks = ClipboardSelection::default();
        for &id in &ids {
            marks.toggle(id, &history).unwrap();
        }
        marks
            .set_separator(ClipboardSeparator::Comma, &history)
            .unwrap();
        let old = marks.revision();
        assert!(!marks.move_mark(ids[0], MoveDirection::Up));
        assert!(!marks.move_mark(ids[2], MoveDirection::Down));
        assert!(!marks.move_mark(u64::MAX, MoveDirection::Up));
        assert_eq!(marks.revision(), old);
        assert!(history.record("New arrival", 2));
        history.toggle_pin(2).unwrap();
        marks.refresh(&history);
        assert!(marks.move_mark(ids[1], MoveDirection::Up));
        assert_ne!(marks.revision(), old);
        let detail = marks.detail(&history, Some(ids[1])).unwrap();
        assert_eq!(detail.body, "Paris, Lima, Tokyo");
        assert_eq!(marks.joined(&history).unwrap(), detail.body);
        let order = detail.clipboard.unwrap().order.unwrap();
        assert_eq!((order.id, order.index, order.count), (ids[1], 0, 3));
        assert!(order.action(MoveDirection::Up).is_none());
        assert!(marks.move_mark(ids[1], MoveDirection::Down));
        assert_eq!(marks.joined(&history).unwrap(), "Lima, Paris, Tokyo");
        assert!(
            marks
                .detail(&history, None)
                .unwrap()
                .clipboard
                .unwrap()
                .order
                .is_none()
        );
    }

    #[test]
    fn bulk_marks_skip_images_and_commit_once_only_if_the_whole_join_fits() {
        let mut history = ClipboardHistory::new();
        assert!(history.record(&"x".repeat(MAX_TEXT_BYTES - 5), 1));
        assert!(history.record("界", 2));
        assert!(history.record_png(b"\x89PNG\r\n\x1a\n", 3));
        assert!(history.record("y", 4));
        let ids: Vec<_> = history
            .picker_entries()
            .map(|(_, copy)| Some(copy.id))
            .collect();
        let mut selection = ClipboardSelection::default();
        selection.toggle(ids[3].unwrap(), &history).unwrap();
        selection
            .set_separator(ClipboardSeparator::Comma, &history)
            .unwrap();
        let before = selection.revision();
        for stale in [None, Some(u64::MAX)] {
            assert_eq!(
                selection.mark_all_text([ids[2], stale].into_iter(), &history),
                Err(MISSING)
            );
        }
        assert!(
            selection
                .mark_all_text([ids[1]].into_iter(), &history)
                .is_err()
        );
        assert_eq!(
            selection.mark_all_text(ids.iter().copied(), &history),
            Err(LIMIT)
        );
        assert_eq!(selection.len(), 1);
        assert_eq!(selection.revision(), before);
        for _ in 0..2 {
            selection
                .mark_all_text(ids[1..].iter().copied(), &history)
                .unwrap();
            assert_eq!(selection.len(), 2);
            assert_eq!(selection.revision(), before + 1);
            let joined = selection.joined(&history).unwrap();
            assert_eq!(joined.len(), MAX_TEXT_BYTES);
            assert!(joined.ends_with(", 界"));
        }
    }

    #[test]
    fn separator_counts_towards_the_byte_budget_and_never_truncates_a_mark() {
        let mut history = ClipboardHistory::new();
        assert!(history.record(&"a".repeat(MAX_TEXT_BYTES - 4), 1));
        assert!(history.record("界", 2));
        assert!(history.record("b", 3));
        assert!(history.record_png(b"\x89PNG\r\n\x1a\n", 4));
        let ids: Vec<_> = history.picker_entries().map(|(_, copy)| copy.id).collect();
        let mut selection = ClipboardSelection::default();
        assert!(selection.toggle(ids[0], &history).is_err());
        selection.toggle(ids[3], &history).unwrap();
        selection.toggle(ids[2], &history).unwrap();
        let before = selection.revision();
        assert_eq!(selection.toggle(ids[1], &history), Err(LIMIT));
        assert_eq!(
            selection.set_separator(ClipboardSeparator::Comma, &history),
            Err(LIMIT)
        );
        assert_eq!(selection.revision(), before);
        let result = selection.joined(&history).unwrap();
        assert_eq!(result.len(), MAX_TEXT_BYTES);
        assert!(result.ends_with("\n界"));
    }
}
