//! Numeric clipboard fields. Read dimensions from the stored PNG header
//! and count the original text, regardless of the visible excerpt.
use super::super::search_terms::Comparison;
use super::{ClipboardEntry, StoredCopy};

// Conditions are sorted once per query. Keep constant-time checks ahead
// of counts that might need a first scan of the original text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Metric {
    Position,
    Size,
    Width,
    Height,
    Lines,
    Chars,
    Words,
}

impl Metric {
    pub(super) fn parse(name: &str) -> Option<Self> {
        match name {
            "pos" | "位置" => Some(Self::Position),
            "size" | "大小" => Some(Self::Size),
            "width" | "宽度" => Some(Self::Width),
            "height" | "高度" => Some(Self::Height),
            "lines" | "行数" => Some(Self::Lines),
            "chars" | "字符数" => Some(Self::Chars),
            "words" | "词数" => Some(Self::Words),
            _ => None,
        }
    }

    pub(super) fn value(self, copy: &StoredCopy, index: usize) -> Option<usize> {
        match (self, &copy.payload) {
            // Pins affect display order, never the full-history position.
            (Self::Position, _) => Some(index + 1),
            (Self::Size, payload) => Some(payload.payload_bytes()),
            (Self::Width, ClipboardEntry::Png { width, .. }) => width.map(|w| w as usize),
            (Self::Height, ClipboardEntry::Png { height, .. }) => height.map(|h| h as usize),
            (Self::Lines, ClipboardEntry::Text { text, .. }) => Some(copy.search.line_count(text)),
            (Self::Chars, ClipboardEntry::Text { text, .. }) => Some(copy.search.char_count(text)),
            (Self::Words, ClipboardEntry::Text { text, .. }) => Some(copy.search.word_count(text)),
            _ => None,
        }
    }

    pub(super) fn comparison(self, raw: &str) -> Option<Comparison> {
        Comparison::parse(raw, |unit| match (self, unit) {
            (_, "") => Some(1),
            (Self::Size, "b" | "ｂ" | "字节") => Some(1),
            (Self::Size, "k" | "kib" | "ｋ" | "ｋｉｂ") => Some(1024),
            (Self::Size, "m" | "mib" | "ｍ" | "ｍｉｂ") => Some(1024 * 1024),
            _ => None,
        })
    }
}
