//! Exact bounded decimal comparison and subtraction for verified values.

use std::cmp::Ordering;

const MAX_DIGITS: usize = 28;
const MAX_SCALE: u32 = 12;

pub(super) struct Number {
    coefficient: i128,
    scale: u32,
    percent: bool,
}

impl Number {
    pub fn is_percent(&self) -> bool {
        self.percent
    }

    pub(super) fn checked_sub(&self, other: &Self) -> Option<(i128, u32)> {
        if self.percent != other.percent {
            return None;
        }
        let scale = self.scale.max(other.scale);
        let difference = align(self, scale)?.checked_sub(align(other, scale)?)?;
        Some((difference, scale))
    }

    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        if self.percent != other.percent {
            return None;
        }
        let scale = self.scale.max(other.scale);
        // At the common scale, at least one operand already fits in i128.
        // If rescaling the other overflows, its sign determines the order.
        match (align(self, scale), align(other, scale)) {
            (Some(left), Some(right)) => Some(left.cmp(&right)),
            (None, Some(_)) => Some(self.coefficient.cmp(&0)),
            (Some(_), None) => Some(other.coefficient.cmp(&0).reverse()),
            (None, None) => None,
        }
    }
}

pub(super) fn parse(text: &str) -> Option<Number> {
    parse_with_scale(text, MAX_SCALE as usize, false)
}

/// Ordering has no computed decimal to render and can preserve every digit.
pub(super) fn parse_for_ordering(text: &str) -> Option<Number> {
    parse_with_scale(text, MAX_DIGITS, true)
}

fn parse_with_scale(text: &str, max_scale: usize, ignore_leading_zero: bool) -> Option<Number> {
    let text = text.trim();
    let percent = text.ends_with('%');
    let raw = text.strip_suffix('%').unwrap_or(text).trim_end();
    let negative = raw.starts_with(['-', '−']);
    let digits = raw.strip_prefix(['-', '−', '+']).unwrap_or(raw);
    let (whole, fraction) = match digits.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (digits, ""),
    };
    // A zero before the decimal point does not contribute a digit to
    // the ordering coefficient. Keep the subtraction input bound as before.
    let whole_digits = if ignore_leading_zero && whole == "0" {
        0
    } else {
        whole.len()
    };
    if whole_digits + fraction.len() > MAX_DIGITS
        || fraction.len() > max_scale
        || (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let coefficient = whole
        .bytes()
        .chain(fraction.bytes())
        .try_fold(0_i128, |value, byte| {
            value.checked_mul(10)?.checked_add(i128::from(byte - b'0'))
        })?;
    Some(Number {
        coefficient: if negative {
            coefficient.checked_neg()?
        } else {
            coefficient
        },
        scale: fraction.len() as u32,
        percent,
    })
}

fn align(number: &Number, scale: u32) -> Option<i128> {
    number
        .coefficient
        .checked_mul(10_i128.checked_pow(scale - number.scale)?)
}

pub(super) fn render(mut result: i128, mut scale: u32) -> String {
    while scale > 0 && result % 10 == 0 {
        result /= 10;
        scale -= 1;
    }
    if scale == 0 {
        return result.to_string();
    }
    let bound = 10_u128.pow(scale);
    let magnitude = result.unsigned_abs();
    let sign = if result < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:0width$}",
        magnitude / bound,
        magnitude % bound,
        width = scale as usize
    )
}
