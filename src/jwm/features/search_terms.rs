//! Shared search keys and grammar. Each picker defines its own fields.
//! Incomplete terms must leave no actionable row.

use icu_normalizer::ComposingNormalizerBorrowed;
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

pub(super) const NFC: ComposingNormalizerBorrowed<'static> = ComposingNormalizerBorrowed::new_nfc();

/// Canonical composition only. Preserve compatibility distinctions such
/// as full-width punctuation. Never use a search key as command input,
/// a path, an identifier or a clipboard payload.
pub(super) fn compose_key(text: String) -> String {
    if text.is_ascii() {
        return text;
    }
    match NFC.normalize(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(normalized) => normalized,
    }
}

pub(super) fn lowercase_key(text: &str) -> String {
    compose_key(text.to_lowercase())
}

/// Shell editing and preview truncation both work on a displayed character,
/// including its combining marks, emoji modifiers and joiners.
pub(super) fn pop_grapheme(text: &mut String) -> bool {
    let Some((start, _)) = text.grapheme_indices(true).next_back() else {
        return false;
    };
    text.truncate(start);
    true
}

/// A suffix of at most `limit` code points, keeping whole displayed
/// characters. Titles and IDs can share a long prefix but differ at the end.
pub(super) fn grapheme_tail(text: &str, mut limit: usize) -> &str {
    let mut start = text.len();
    for (at, cluster) in text.grapheme_indices(true).rev() {
        let Some(left) = limit.checked_sub(cluster.chars().count()) else {
            break;
        };
        start = at;
        limit = left;
        if limit == 0 {
            break;
        }
    }
    &text[start..]
}

/// Strip formatting controls from display copies only. Never change the
/// underlying title, path, command or text offered to the clipboard.
pub(super) fn directional_control(ch: char) -> bool {
    matches!(ch,
        '\u{061c}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}'
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Term<'a, F> {
    pub(super) field: Option<F>,
    pub(super) value: &'a str,
    pub(super) excluded: bool,
    pub(super) quoted: bool,
}

// Preserve unknown prefixes, including URLs and times, as ordinary words.
fn field_prefix<'a, F>(
    input: &'a str,
    field_for: &impl Fn(&str) -> Option<F>,
) -> Option<(F, &'a str)> {
    let end = input.find(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    let rest = input[end..].strip_prefix([':', '：'])?;
    Some((field_for(&input[..end])?, rest))
}

/// Values borrow the caller's normalized query. Quoting a whole term
/// protects a literal field name or leading minus.
pub(super) fn parse<F>(
    mut input: &str,
    field_for: impl Fn(&str) -> Option<F>,
) -> Option<Vec<Term<'_, F>>> {
    let mut terms = Vec::new();
    loop {
        input = input.trim_start();
        if input.is_empty() {
            return Some(terms);
        }
        let excluded = input.strip_prefix(['-', '－']);
        input = excluded.unwrap_or(input);
        let (field, remaining) = match field_prefix(input, &field_for) {
            Some((field, rest)) => (Some(field), rest),
            None => (None, input),
        };
        input = remaining;
        let mut chars = input.chars();
        let closing = match chars.next()? {
            '"' => Some('"'),
            '“' => Some('”'),
            _ => None,
        };
        let (value, rest) = if let Some(close) = closing {
            let (value, rest) = chars.as_str().split_once(close)?;
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                return None;
            }
            (value, rest)
        } else {
            input.split_at(input.find(char::is_whitespace).unwrap_or(input.len()))
        };
        if value.trim().is_empty() {
            return None;
        }
        terms.push(Term {
            field,
            value,
            excluded: excluded.is_some(),
            quoted: closing.is_some(),
        });
        input = rest;
    }
}

/// Split a scoped launcher query into ranked words and mandatory conditions.
/// Preserve the exact spacing of ordinary searches for phrase ranking. Most
/// edits contain no syntax, so they don't need a token vector or a new string.
pub(super) fn ranked<'a, F>(
    input: &'a str,
    field_for: impl Fn(&str) -> Option<F>,
    mut condition: impl FnMut(Term<'a, F>) -> Option<()>,
) -> Option<Cow<'a, str>> {
    if !input.contains([':', '：', '"', '“', '-', '－']) {
        return Some(input.into());
    }
    let terms = parse(input, field_for)?;
    let strict = |term: &Term<'_, F>| term.field.is_some() || term.excluded || term.quoted;
    if !terms.iter().any(strict) {
        return Some(input.into());
    }
    let mut words = String::new();
    for term in terms {
        if strict(&term) {
            condition(term)?;
        } else {
            if !words.is_empty() {
                words.push(' ');
            }
            words.push_str(term.value);
        }
    }
    Some(words.into())
}

/// Numeric filters accept ASCII and full-width digits without changing text.
pub(super) fn number(value: &str) -> Option<u32> {
    if value.is_empty() {
        return None;
    }
    value.chars().try_fold(0u32, |acc, ch| {
        let digit = match ch {
            '0'..='9' => ch as u32 - '0' as u32,
            '０'..='９' => ch as u32 - '０' as u32,
            _ => return None,
        };
        acc.checked_mul(10)?.checked_add(digit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_filters_require_a_complete_bounded_number() {
        assert_eq!(number("０"), Some(0));
        assert_eq!(number("４29496729５"), Some(u32::MAX));
        for invalid in ["", "-1", "3.5", " 4", "１２Ｍ", "4294967296"] {
            assert_eq!(number(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn ordinary_ranked_searches_keep_spacing_and_borrow_the_input() {
        for input in ["one  two", "网页 搜索", "https://example.org", "a-b  c"] {
            let words = ranked(input, |_| None::<()>, |_| unreachable!()).unwrap();
            assert!(matches!(words, Cow::Borrowed(s) if s == input));
        }
    }
}
