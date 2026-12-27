//! Numeric clipboard fields. Read dimensions from the stored PNG header
//! and count the original text, regardless of the visible excerpt.
use super::super::search_terms::number;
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
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Comparison {
    Equal(usize),
    Less(usize),
    AtMost(usize),
    Greater(usize),
    AtLeast(usize),
}

impl Comparison {
    pub(super) fn parse(metric: Metric, raw: &str) -> Option<Self> {
        let (op, quantity) = raw.split_at(raw.find(char::is_numeric)?);
        let (digits, unit) = quantity.split_at(
            quantity
                .find(|ch: char| !ch.is_numeric())
                .unwrap_or(quantity.len()),
        );
        let factor = match (metric, unit) {
            (_, "") | (Metric::Size, "b" | "字节") => 1,
            (Metric::Size, "k" | "kib") => 1024,
            (Metric::Size, "m" | "mib") => 1024 * 1024,
            _ => return None,
        };
        let n = number(digits)?.checked_mul(factor)? as usize;
        match op {
            "" | "=" | "＝" => Some(Self::Equal(n)),
            "<" | "＜" => Some(Self::Less(n)),
            "<=" | "＜＝" | "≤" => Some(Self::AtMost(n)),
            ">" | "＞" => Some(Self::Greater(n)),
            ">=" | "＞＝" | "≥" => Some(Self::AtLeast(n)),
            _ => None,
        }
    }

    pub(super) fn matches(self, actual: usize) -> bool {
        match self {
            Self::Equal(n) => actual == n,
            Self::Less(n) => actual < n,
            Self::AtMost(n) => actual <= n,
            Self::Greater(n) => actual > n,
            Self::AtLeast(n) => actual >= n,
        }
    }
}
