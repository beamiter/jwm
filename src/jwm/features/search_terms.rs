//! Shared search keys and grammar. Each picker defines its own fields.
//! Incomplete terms must leave no actionable row.

mod comparison;
pub(super) use comparison::Comparison;

use icu_normalizer::ComposingNormalizerBorrowed;
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

pub(super) const NFC: ComposingNormalizerBorrowed<'static> = ComposingNormalizerBorrowed::new_nfc();

/// Unknown and future timestamps must fail even an excluded age test.
pub(super) fn age_seconds(snapshot_ms: u64, timestamp_ms: u64) -> Option<u64> {
    if timestamp_ms == 0 {
        return None;
    }
    Some(snapshot_ms.checked_sub(timestamp_ms)? / 1_000)
}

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

// Lowercase and canonical composition can also produce ASCII from
// non-ASCII input. In addition to İ and K, two punctuation marks
// normalize to ASCII semicolon and backtick.
fn may_fold_to_ascii(field: &str) -> bool {
    field.contains('İ')
        || field.contains('K')
        || field.contains('\u{037e}')
        || field.contains('\u{1fef}')
}

// CJK compatibility ideographs can normalize to ordinary Han. Check
// the two UTF-8 lead bytes first, so a long Han title stays a byte search.
fn may_fold_to_han(field: &str) -> bool {
    let bytes = field.as_bytes();
    memchr::memchr2(0xef, 0xf0, bytes).is_some()
        && field.contains(|ch| matches!(ch, '\u{f900}'..='\u{faff}' | '\u{2f800}'..='\u{2fa1f}'))
}

// U+0300..U+036F contains the combining marks that can compose with
// ASCII letters. Another mark can intervene before canonical reordering.
fn may_compose_latin(bytes: &[u8]) -> bool {
    memchr::memchr2(0xcc, 0xcd, bytes).is_some()
}

fn is_han(ch: char) -> bool {
    matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

const MAX_SCAN_BYTES: usize = 32;
const LATIN1_LEAD: u8 = 0xc3;

// For this Latin-1 range, every scalar that lowercases to the target
// starts with UTF-8 byte 0xC3. Exclude å, which can also come from Å.
fn needs_latin1_byte(ch: char) -> bool {
    ('à'..='þ').contains(&ch) && ch != 'å'
}

#[derive(Debug)]
enum Lookup {
    Long,
    Ascii,
    Han,
    AsciiAndHan,
    Latin1,
    Unicode,
}

impl Lookup {
    fn new(needle: &str) -> Self {
        // Bound the cost of byte comparisons with repeated prefixes.
        if !(1..=MAX_SCAN_BYTES).contains(&needle.len()) {
            return Self::Long;
        }
        if needle.is_ascii() {
            return Self::Ascii;
        }
        if needle.chars().all(is_han) {
            return Self::Han;
        }
        if needle.chars().all(|ch| ch.is_ascii() || is_han(ch)) {
            return Self::AsciiAndHan;
        }
        if needle.chars().any(needs_latin1_byte) {
            return Self::Latin1;
        }
        Self::Unicode
    }
}

// The parser's quoted flag is no longer needed here. Classify each
// borrowed value once per edit, keeping the live term compact.
#[derive(Debug)]
pub(super) struct TextTerm<'a, F> {
    pub(super) field: Option<F>,
    pub(super) excluded: bool,
    value: &'a str,
    lookup: Lookup,
    may_have_ascii_alias: bool,
}

impl<'a, F> TextTerm<'a, F> {
    pub(super) fn new(term: Term<'a, F>) -> Self {
        Self {
            field: term.field,
            excluded: term.excluded,
            value: term.value,
            lookup: Lookup::new(term.value),
            may_have_ascii_alias: term.value.len() <= MAX_SCAN_BYTES
                && term.value.contains(['i', 'k', ';', '`']),
        }
    }

    /// Picker-specific aliases and prefix checks use the same normalized
    /// spelling as the general substring matcher.
    pub(super) fn value(&self) -> &'a str {
        self.value
    }

    /// The cache belongs to one original field for the duration of this query.
    pub(super) fn contains(&self, field: &str, folded: &mut Option<String>) -> bool {
        let needle = self.value;
        if field.is_empty() {
            return false;
        }
        if let Some(text) = folded {
            return text.contains(needle);
        }
        let bytes = field.as_bytes();
        if !matches!(self.lookup, Lookup::Ascii | Lookup::Long) && field.is_ascii() {
            return false;
        }
        match self.lookup {
            Lookup::Han => {
                if field.contains(needle) {
                    return true;
                }
                if !may_fold_to_han(field) {
                    return false;
                }
            }
            Lookup::Ascii | Lookup::AsciiAndHan => {
                let pattern = needle.as_bytes();
                let last = pattern.len() - 1;
                // On long names, rule out either endpoint in bulk before
                // allocating. Use bulk lowercase for long ASCII runs to bound
                // the cost of checking repeated prefixes.
                let longer = bytes.len() > 64;
                let missing =
                    |ch: u8| memchr::memchr2(ch, ch.to_ascii_uppercase(), bytes).is_none();
                let found = if longer && (missing(pattern[0]) || missing(pattern[last])) {
                    None
                } else if longer && field.is_ascii() {
                    return folded
                        .get_or_insert_with(|| field.to_ascii_lowercase())
                        .contains(needle);
                } else {
                    bytes.windows(pattern.len()).position(|part| {
                        part[0].to_ascii_lowercase() == pattern[0]
                            && part[last].to_ascii_lowercase() == pattern[last]
                            && part[1..].eq_ignore_ascii_case(&pattern[1..])
                    })
                };
                if let Some(at) = found {
                    // A mark after the last ASCII letter can remove a match
                    // (Cafe + acute). Check the composed field in that case.
                    let tail = &bytes[at + pattern.len()..];
                    if tail.first().is_none_or(u8::is_ascii) || !may_compose_latin(tail) {
                        return true;
                    }
                } else {
                    let alias = (self.may_have_ascii_alias
                        && !field.is_ascii()
                        && may_fold_to_ascii(field))
                        || (matches!(self.lookup, Lookup::AsciiAndHan) && may_fold_to_han(field));
                    if !alias {
                        return false;
                    }
                }
            }
            // A decomposed Latin letter can compose even in the absence
            // of a Latin-1 scalar. All its accents start with CC or CD.
            Lookup::Latin1 if memchr::memchr3(LATIN1_LEAD, 0xcc, 0xcd, bytes).is_none() => {
                return false;
            }
            _ => {}
        }
        // Cache the entire original field's lowercase form so contextual
        // mappings such as Greek final sigma retain their surroundings.
        folded
            .get_or_insert_with(|| lowercase_key(field))
            .contains(needle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_search_tracks_unicode_lowercase_mappings() {
        // Keep the fast-path exceptions in sync with Rust's Unicode tables.
        for ch in '\0'..=char::MAX {
            for lower in ch.to_lowercase() {
                if !ch.is_ascii() && lower.is_ascii() {
                    assert!(may_fold_to_ascii(ch.encode_utf8(&mut [0; 4])), "{ch:?}");
                }
                if needs_latin1_byte(lower) {
                    assert_eq!(
                        ch.encode_utf8(&mut [0; 4]).as_bytes()[0],
                        LATIN1_LEAD,
                        "{ch:?}"
                    );
                }
                if is_han(ch) || is_han(lower) {
                    assert_eq!(ch, lower);
                }
            }
        }
    }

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
