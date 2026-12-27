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
