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
    // One clock per picker result set, including when the marks hide every row.
    pub(in crate::jwm::features) age_snapshot_ms: Option<u64>,
    separator: ClipboardSeparator,
}

fn text(history: &ClipboardHistory, id: u64) -> Result<&str, &'static str> {
    match history.entry_by_id(id) {
        Some(ClipboardEntry::Text { text, .. }) => Ok(text),
        Some(ClipboardEntry::Png { .. }) => Err("Select text only · Images cannot be combined"),
        None => Err(MISSING),
    }
}

// Use the same compact JSON encoder for sizing and copying. A selection
// can be rejected before allocating any of its expanded escape sequences.
#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ClipboardSeparator {
    // The encoded byte count must fit before changing any marks or format.
    fn field_bytes(self, value: &str) -> usize {
        match self {
            Self::Json => {
                let mut count = ByteCount::default();
                serde_json::to_writer(&mut count, value)
                    .expect("counting a JSON string cannot fail");
                count.0
            }
            // Quote all CSV fields, including leading and trailing whitespace.
            Self::Csv => value.len() + 2 + memchr::memchr_iter(b'"', value.as_bytes()).count(),
            _ => value.len(),
        }
    }

    fn append_field(self, out: &mut String, value: &str) {
        if self == Self::Json {
            out.push_str(&serde_json::to_string(value).expect("serializing a string cannot fail"));
            return;
        }
        if self != Self::Csv {
            out.push_str(value);
            return;
        }
        out.push('"');
        for part in value.split_inclusive('"') {
            out.push_str(part);
            if part.ends_with('"') {
                out.push('"');
            }
        }
        out.push('"');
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

    pub(crate) fn move_mark(&mut self, id: u64, direction: MoveDirection, to_edge: bool) -> bool {
        let Some(order) = self.order(id) else {
            return false;
        };
        let Some(next) = direction.neighbor(order.index, order.count) else {
            return false;
        };
        if to_edge {
            // Rotate the full marked order, including copies hidden by a filter.
            // The neighbor check above also rejects an already-reached end.
            match direction {
                MoveDirection::Up => self.ids[..=order.index].rotate_right(1),
                MoveDirection::Down => self.ids[order.index..].rotate_left(1),
            }
        } else {
            self.ids.swap(order.index, next);
        }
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
            if self.bytes(history, self.separator)? + extra + self.separator.field_bytes(next)
                > MAX_TEXT_BYTES
            {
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
        let brackets = if separator == ClipboardSeparator::Json {
            2
        } else {
            0
        };
        self.ids
            .iter()
            .try_fold(separators + brackets, |total, &id| {
                let bytes = total + separator.field_bytes(text(history, id)?);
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
        if self.separator == ClipboardSeparator::Json {
            joined.push('[');
        }
        for (i, &id) in self.ids.iter().enumerate() {
            if i > 0 {
                joined.push_str(self.separator.text());
            }
            self.separator.append_field(&mut joined, text(history, id)?);
        }
        if self.separator == ClipboardSeparator::Json {
            joined.push(']');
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
        let json = self.separator == ClipboardSeparator::Json;
        let mut body = String::new();
        if json {
            body.push('[');
        }
        let boundary = match self.separator {
            ClipboardSeparator::Tab => "  →  ",
            other => other.text(),
        };
        for (i, &id) in self.ids.iter().take(12).enumerate() {
            if i > 0 {
                body.push_str(boundary);
            }
            let raw = text(history, id).ok()?;
            let excerpt = if super::web_link(raw) {
                super::variant(raw, ClipboardAction::Host).unwrap_or_else(|| "Web link".into())
            } else if json {
                // Keep tabs and line breaks visible as JSON escapes.
                let mut out = String::new();
                let mut chars = 0;
                for ch in raw.chars().filter(|&c| !super::directional_control(c)) {
                    if super::push_preview_char(&mut out, &mut chars, ch) {
                        break;
                    }
                }
                out
            } else {
                super::preview_chars(raw.chars().filter(|&c| !super::directional_control(c)))
            };
            self.separator
                .append_field(&mut body, if excerpt.is_empty() { "…" } else { &excerpt });
        }
        if self.len() > 12 {
            body.push_str(boundary);
            if json {
                self.separator.append_field(&mut body, "…");
            } else {
                body.push('…');
            }
        }
        if json {
            body.push(']');
        }
        Some(PickerDetail {
            category: match self.separator {
                ClipboardSeparator::Lines => "Copy order",
                ClipboardSeparator::Tab => "Tab preview",
                ClipboardSeparator::Csv => "CSV preview",
                ClipboardSeparator::Json => "JSON preview",
                _ => "Preview",
            },
            caption: format!(
                "{} selected · {}",
                self.len(),
                super::format_byte_size(bytes)
            ),
            title: String::new(),
            body,
            clipboard: Some(Box::new(ClipboardPreview {
                id: self.revision,
                order: selected.and_then(|id| self.order(id)),
                swatch: None,
                cleaned_link: None,
                json: [false; 2],
                actions: [
                    Some((
                        ClipboardAction::CopyMarked(self.separator),
                        match self.separator {
                            ClipboardSeparator::Lines => "New lines",
                            ClipboardSeparator::Space => "Spaces",
                            ClipboardSeparator::Comma => "Commas and spaces",
                            ClipboardSeparator::Tab => "Tabs",
                            ClipboardSeparator::Csv => "Quoted CSV row",
                            ClipboardSeparator::Json => "JSON string array",
                        }
                        .into(),
                    )),
                    None,
                    None,
                ],
                shortcuts: [false; ClipboardSeparator::ALL.len()],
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
    fn tab_and_csv_keep_original_fields_but_preview_only_safe_excerpts() {
        let mut history = ClipboardHistory::new();
        let mut marks = ClipboardSelection::default();
        let fields = [
            " Paris, 東京 ",
            "a\"b\"",
            "x\ry\nz\r\nw\t!",
            "=2+2",
            "https://example.org/?token=private",
        ];
        for field in fields {
            assert!(history.record(field, 1));
            marks.toggle(history.entries[0].id, &history).unwrap();
        }
        marks
            .set_separator(ClipboardSeparator::Tab, &history)
            .unwrap();
        assert_eq!(marks.joined(&history).unwrap(), fields.join("\t"));
        let tab = marks.detail(&history, None).unwrap();
        assert!(tab.body.contains("  →  "));
        assert!(!tab.body.contains("private"));

        let before = marks.revision();
        marks
            .set_separator(ClipboardSeparator::Csv, &history)
            .unwrap();
        assert_ne!(marks.revision(), before);
        let csv = marks.joined(&history).unwrap();
        assert_eq!(
            csv,
            "\" Paris, 東京 \",\"a\"\"b\"\"\",\"x\ry\nz\r\nw\t!\",\"=2+2\",\"https://example.org/?token=private\""
        );
        assert_eq!(
            marks.bytes(&history, ClipboardSeparator::Csv),
            Ok(csv.len())
        );
        let detail = marks.detail(&history, None).unwrap();
        assert!(detail.body.contains("\"a\"\"b\"\"\""));
        assert!(detail.body.ends_with("\"example.org\""));
        assert!(!detail.body.contains("private"));
        assert_eq!(
            detail.caption,
            format!("5 selected · {}", super::super::format_byte_size(csv.len()))
        );
        marks.reverse();
        assert!(
            marks
                .joined(&history)
                .unwrap()
                .ends_with("\" Paris, 東京 \"")
        );
        marks
            .set_separator(ClipboardSeparator::Lines, &history)
            .unwrap();
        assert_eq!(
            marks.joined(&history).unwrap(),
            fields.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }

    #[test]
    fn json_copies_original_strings_but_previews_only_safe_excerpts() {
        let mut history = ClipboardHistory::new();
        let mut marks = ClipboardSelection::default();
        let fields = [
            "  中文😀 \"one\" \\ \r\n\t ",
            "null",
            "42",
            "\u{0000}\u{0008}\u{000c}\u{001f}\u{202e}end",
            "https://example.org/?token=private",
        ];
        for value in fields {
            assert!(history.record(value, 1));
            marks.toggle(history.entries[0].id, &history).unwrap();
        }
        marks
            .set_separator(ClipboardSeparator::Json, &history)
            .unwrap();
        let encoded = marks.joined(&history).unwrap();
        assert_eq!(encoded, serde_json::to_string(&fields).unwrap());
        assert_eq!(
            marks.bytes(&history, ClipboardSeparator::Json),
            Ok(encoded.len())
        );
        let detail = marks.detail(&history, None).unwrap();
        assert_eq!(detail.category, "JSON preview");
        assert!(detail.body.contains(r#"\r\n\t "#));
        assert!(!detail.body.contains("private"));
        assert!(!detail.body.contains('\u{202e}'));
        let preview: Vec<String> = serde_json::from_str(&detail.body).unwrap();
        assert_eq!(preview[0], fields[0]);
        assert_eq!(preview.last().unwrap(), "example.org");
        marks.reverse();
        let reversed: Vec<String> = serde_json::from_str(&marks.joined(&history).unwrap()).unwrap();
        assert_eq!(reversed, fields.into_iter().rev().collect::<Vec<_>>());
        marks.clear();
        assert_eq!(marks.separator(), ClipboardSeparator::Lines);
        assert_eq!(marks.joined(&history), Err(MISSING));
    }

    #[test]
    fn json_brackets_and_escape_bytes_count_before_any_change() {
        let mut history = ClipboardHistory::new();
        let mut marks = ClipboardSelection::default();
        let slashes = "\\".repeat((MAX_TEXT_BYTES - 4) / 2);
        assert!(history.record(&slashes, 1));
        marks.toggle(history.entries[0].id, &history).unwrap();
        marks
            .set_separator(ClipboardSeparator::Json, &history)
            .unwrap();
        let before = marks.revision();
        let joined = marks.joined(&history).unwrap();
        assert_eq!(joined.len(), MAX_TEXT_BYTES);
        assert_eq!(joined, serde_json::to_string(&[&slashes]).unwrap());
        assert!(history.record("x", 2));
        let next = history.entries[0].id;
        assert_eq!(marks.toggle(next, &history), Err(LIMIT));
        assert_eq!(
            marks.mark_all_text([Some(next)].into_iter(), &history),
            Err(LIMIT)
        );
        assert_eq!(marks.revision(), before);
        assert_eq!(marks.joined(&history).unwrap(), joined);
        marks
            .set_separator(ClipboardSeparator::Csv, &history)
            .unwrap();
        marks.toggle(next, &history).unwrap();
        let before = marks.revision();
        assert_eq!(
            marks.set_separator(ClipboardSeparator::Json, &history),
            Err(LIMIT)
        );
        assert_eq!(marks.separator(), ClipboardSeparator::Csv);
        assert_eq!(marks.revision(), before);
    }

    #[test]
    fn csv_escaping_counts_toward_the_limit_for_format_single_and_bulk_changes() {
        let mut history = ClipboardHistory::new();
        let quotes = "\"".repeat(MAX_TEXT_BYTES / 2 - 1);
        assert!(history.record(&quotes, 1));
        let quoted = history.entries[0].id;
        assert!(history.record("界", 2));
        let extra = history.entries[0].id;
        let mut marks = ClipboardSelection::default();
        marks.toggle(quoted, &history).unwrap();
        marks
            .set_separator(ClipboardSeparator::Csv, &history)
            .unwrap();
        let before = marks.revision();
        assert_eq!(marks.joined(&history).unwrap(), "\"".repeat(MAX_TEXT_BYTES));
        assert_eq!(marks.toggle(extra, &history), Err(LIMIT));
        assert_eq!(
            marks.mark_all_text([Some(extra)].into_iter(), &history),
            Err(LIMIT)
        );
        assert_eq!(marks.len(), 1);
        assert_eq!(marks.revision(), before);

        marks
            .set_separator(ClipboardSeparator::Tab, &history)
            .unwrap();
        marks.toggle(extra, &history).unwrap();
        let before = marks.revision();
        assert_eq!(
            marks.set_separator(ClipboardSeparator::Csv, &history),
            Err(LIMIT)
        );
        assert_eq!(marks.revision(), before);
        assert_eq!(marks.joined(&history).unwrap(), format!("{quotes}\t界"));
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
        assert!(!marks.move_mark(ids[0], MoveDirection::Up, false));
        assert!(!marks.move_mark(ids[2], MoveDirection::Down, false));
        assert!(!marks.move_mark(u64::MAX, MoveDirection::Up, false));
        assert_eq!(marks.revision(), old);
        assert!(history.record("New arrival", 2));
        history.toggle_pin(2).unwrap();
        marks.refresh(&history);
        assert!(marks.move_mark(ids[1], MoveDirection::Up, false));
        assert_ne!(marks.revision(), old);
        let detail = marks.detail(&history, Some(ids[1])).unwrap();
        assert_eq!(detail.body, "Paris, Lima, Tokyo");
        assert_eq!(marks.joined(&history).unwrap(), detail.body);
        let order = detail.clipboard.unwrap().order.unwrap();
        assert_eq!((order.id, order.index, order.count), (ids[1], 0, 3));
        assert!(order.action(MoveDirection::Up).is_none());
        assert!(marks.move_mark(ids[1], MoveDirection::Down, false));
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
    fn moving_to_either_end_preserves_every_other_mark_and_updates_the_preview_once() {
        let mut history = ClipboardHistory::new();
        let mut marks = ClipboardSelection::default();
        for value in ["A", "B", "C", "D", "E"] {
            assert!(history.record(value, 1));
            marks.toggle(history.entries[0].id, &history).unwrap();
        }
        marks
            .set_separator(ClipboardSeparator::Comma, &history)
            .unwrap();
        let id = marks.ids[2];
        let before = marks.revision();
        assert!(!marks.move_mark(u64::MAX, MoveDirection::Up, true));
        for (direction, index, body, revision) in [
            (MoveDirection::Up, 0, "C, A, B, D, E", before + 1),
            (MoveDirection::Down, 4, "A, B, D, E, C", before + 2),
        ] {
            assert!(marks.move_mark(id, direction, true));
            assert!(!marks.move_mark(id, direction, true));
            assert_eq!(marks.revision(), revision);
            let detail = marks.detail(&history, Some(id)).unwrap();
            assert_eq!(detail.body, body);
            assert_eq!(marks.joined(&history).unwrap(), body);
            let preview = detail.clipboard.unwrap();
            assert_eq!(preview.id, revision);
            assert_eq!(preview.order.unwrap().index, index);
        }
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
