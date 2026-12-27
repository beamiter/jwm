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
    Inclusive(usize, usize),
}

impl Comparison {
    pub(super) fn parse(metric: Metric, raw: &str) -> Option<Self> {
        if let Some((start, end)) = raw
            .split_once(['-', '－'])
            .or_else(|| raw.split_once(".."))
            .or_else(|| raw.split_once("．．"))
        {
            let (lo, first_unit) = quantity(metric, start)?;
            let (hi, last_unit) = quantity(metric, end)?;
            // A single trailing unit covers both bounds. If the first
            // has a unit, wait for the second so typing 1B-2M cannot
            // briefly select an unintended range during an exclusion.
            if first_unit.is_some() && last_unit.is_none() {
                return None;
            }
            let scale = last_unit.unwrap_or(1);
            let lo = lo.checked_mul(first_unit.unwrap_or(scale))? as usize;
            let hi = hi.checked_mul(scale)? as usize;
            return match lo.cmp(&hi) {
                std::cmp::Ordering::Less => Some(Self::Inclusive(lo, hi)),
                std::cmp::Ordering::Equal => Some(Self::Equal(lo)),
                std::cmp::Ordering::Greater => None,
            };
        }
        let (op, value) = raw.split_at(raw.find(char::is_numeric)?);
        let (n, unit) = quantity(metric, value)?;
        let n = n.checked_mul(unit.unwrap_or(1))? as usize;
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
            Self::Inclusive(lo, hi) => (lo..=hi).contains(&actual),
        }
    }
}

// Distinguish an omitted size unit from explicit bytes. Both operands are
// slices of the normalized query and are parsed before inspecting any rows.
fn quantity(metric: Metric, raw: &str) -> Option<(u32, Option<u32>)> {
    let (digits, unit) = raw.split_at(raw.find(|ch: char| !ch.is_numeric()).unwrap_or(raw.len()));
    let factor = match (metric, unit) {
        (_, "") => None,
        (Metric::Size, "b" | "ｂ" | "字节") => Some(1),
        (Metric::Size, "k" | "kib" | "ｋ" | "ｋｉｂ") => Some(1024),
        (Metric::Size, "m" | "mib" | "ｍ" | "ｍｉｂ") => Some(1024 * 1024),
        _ => return None,
    };
    Some((number(digits)?, factor))
}
