//! Numeric search fields share checked decimal comparisons and inclusive ranges.

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::jwm::features) enum Comparison {
    Equal(u64),
    Less(u64),
    AtMost(u64),
    Greater(u64),
    AtLeast(u64),
    Inclusive(u64, u64),
}

impl Comparison {
    pub(in crate::jwm::features) fn age(raw: &str) -> Option<Self> {
        Self::parse(raw, |unit| match unit {
            "s" | "ｓ" | "秒" => Some(1),
            "m" | "ｍ" | "分" | "分钟" => Some(60),
            "h" | "ｈ" | "时" | "小时" => Some(3_600),
            "d" | "ｄ" | "天" | "日" => Some(86_400),
            _ => None,
        })
    }

    /// Interpret a trailing unit as applying to both ends of a range.
    /// Each field decides whether an empty unit is valid.
    pub(in crate::jwm::features) fn parse(
        raw: &str,
        scale_for: impl Fn(&str) -> Option<u32>,
    ) -> Option<Self> {
        if let Some((start, end)) = raw
            .split_once(['-', '－'])
            .or_else(|| raw.split_once(".."))
            .or_else(|| raw.split_once("．．"))
        {
            let (lo, first_unit) = quantity(start)?;
            let (hi, last_unit) = quantity(end)?;
            // A single trailing unit covers both bounds. If the first
            // has a unit, wait for the second so typing 1B-2M cannot
            // briefly select an unintended range during an exclusion.
            if !first_unit.is_empty() && last_unit.is_empty() {
                return None;
            }
            let scale = scale_for(last_unit)?;
            let first_scale = if first_unit.is_empty() {
                scale
            } else {
                scale_for(first_unit)?
            };
            let lo = u64::from(lo.checked_mul(first_scale)?);
            let hi = u64::from(hi.checked_mul(scale)?);
            return match lo.cmp(&hi) {
                std::cmp::Ordering::Less => Some(Self::Inclusive(lo, hi)),
                std::cmp::Ordering::Equal => Some(Self::Equal(lo)),
                std::cmp::Ordering::Greater => None,
            };
        }
        let (op, value) = raw.split_at(raw.find(char::is_numeric)?);
        let (n, unit) = quantity(value)?;
        let n = u64::from(n.checked_mul(scale_for(unit)?)?);
        match op {
            "" | "=" | "＝" => Some(Self::Equal(n)),
            "<" | "＜" => Some(Self::Less(n)),
            "<=" | "＜＝" | "≤" => Some(Self::AtMost(n)),
            ">" | "＞" => Some(Self::Greater(n)),
            ">=" | "＞＝" | "≥" => Some(Self::AtLeast(n)),
            _ => None,
        }
    }

    pub(in crate::jwm::features) fn matches(self, actual: u64) -> bool {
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

fn quantity(raw: &str) -> Option<(u32, &str)> {
    let (digits, unit) = raw.split_at(raw.find(|ch: char| !ch.is_numeric()).unwrap_or(raw.len()));
    Some((super::number(digits)?, unit))
}
