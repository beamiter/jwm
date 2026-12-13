//! Bounded source-borrowed choices; IDs never stand for rewritten quotations.

use super::{MAX_QUOTE_BYTES, MAX_SOURCE_BYTES, MAX_SOURCES, ModelPassage, quote_offset};
use serde::Serialize;

const MAX_SPANS: usize = 96;
const MIN_SEGMENT_BYTES: usize = 64;

#[derive(Serialize)]
pub(super) struct EvidenceSpan<'a> {
    pub id: u32,
    pub source: u32,
    pub text: &'a str,
}

pub(super) fn candidates<'a>(passages: &[ModelPassage<'a>]) -> Vec<EvidenceSpan<'a>> {
    if passages.len() > MAX_SOURCES
        || passages
            .iter()
            .try_fold(0usize, |used, passage| used.checked_add(passage.text.len()))
            .is_none_or(|used| used > MAX_SOURCE_BYTES)
    {
        return Vec::new();
    }
    let mut output = Vec::new();
    for passage in passages {
        // A source ordinal must identify exactly one supplied source.
        if passage.id == 0
            || passages
                .iter()
                .filter(|other| other.id == passage.id)
                .count()
                != 1
        {
            continue;
        }
        let mut emit = |text: &'a str| {
            let text = text.trim();
            if output.len() < MAX_SPANS
                && !output
                    .iter()
                    .any(|span: &EvidenceSpan<'_>| span.source == passage.id && span.text == text)
                && quote_offset(passage.text, text).is_some()
            {
                output.push(EvidenceSpan {
                    id: output.len() as u32 + 1,
                    source: passage.id,
                    text,
                });
            }
        };
        let mut start = 0;
        let mut offset = 0;
        for line in passage.text.split_inclusive('\n') {
            if line.trim().is_empty() {
                excerpts(&passage.text[start..offset], &mut emit);
                start = offset + line.len();
            }
            offset += line.len();
        }
        excerpts(&passage.text[start..], &mut emit);
    }
    output
}

fn excerpts<'a>(text: &'a str, emit: &mut impl FnMut(&'a str)) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if text.len() <= MAX_QUOTE_BYTES {
        emit(text);
    }
    let mut pending = 0;
    for end in sentence_ends(text)
        .into_iter()
        .chain(std::iter::once(text.len()))
    {
        if end <= pending {
            continue;
        }
        let excerpt = &text[pending..end];
        if excerpt.len() > MAX_QUOTE_BYTES {
            chunks(excerpt, emit);
            pending = end;
        } else if excerpt.len() >= MIN_SEGMENT_BYTES || end == text.len() {
            emit(excerpt);
            pending = end;
        }
    }
}

fn sentence_ends(text: &str) -> Vec<usize> {
    let mut ends = Vec::new();
    for (at, ch) in text.char_indices() {
        if !matches!(ch, '.' | '?' | '!' | '。' | '？' | '！') {
            continue;
        }
        let after = at + ch.len_utf8();
        // Decimal values and dotted identifiers remain one source fragment.
        if ch == '.'
            && text[..at].chars().next_back().is_some_and(char::is_numeric)
            && text[after..].chars().next().is_some_and(char::is_numeric)
        {
            continue;
        }
        let mut end = after;
        for next in text[after..].chars() {
            if matches!(next, '"' | '\'' | '”' | '’' | ')' | ']' | '）' | '】') {
                end += next.len_utf8();
            } else {
                break;
            }
        }
        if end == text.len()
            || text[end..].chars().next().is_some_and(char::is_whitespace)
            || matches!(ch, '。' | '？' | '！')
        {
            ends.push(end);
        }
    }
    ends
}

fn chunks<'a>(mut text: &'a str, emit: &mut impl FnMut(&'a str)) {
    while text.len() > MAX_QUOTE_BYTES {
        let max = text.floor_char_boundary(MAX_QUOTE_BYTES);
        let mut clause = None;
        let mut space = None;
        for (at, ch) in text[..max].char_indices() {
            let end = at + ch.len_utf8();
            if end < MIN_SEGMENT_BYTES {
                continue;
            }
            if ch.is_whitespace() {
                space = Some(end);
            }
            if matches!(ch, ';' | '；' | ':' | '\n') {
                // Keep clock times and ratio-like numeric cells intact.
                let numeric_colon = ch == ':'
                    && text[..at].chars().next_back().is_some_and(char::is_numeric)
                    && text[end..].chars().next().is_some_and(char::is_numeric);
                if !numeric_colon {
                    clause = Some(end);
                }
            }
        }
        let end = clause.or(space).unwrap_or(max);
        emit(&text[..end]);
        text = &text[end..];
    }
    emit(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_are_original_unique_utf8_and_deterministic() {
        let source = "  Neptune\n\nThe measured gain is 3.14159 and the clock reads 12:30. The result is stable.\n\n中文结果为三点五。后续说明保留原文。\n";
        let passages = [ModelPassage {
            id: 7,
            text: source,
        }];
        let spans = candidates(&passages);
        assert!(spans.iter().any(|span| span.text == "Neptune"));
        assert!(
            spans
                .iter()
                .any(|span| span.text.contains("3.14159") && span.text.contains("12:30"))
        );
        for (index, span) in spans.iter().enumerate() {
            assert_eq!(span.id, index as u32 + 1);
            assert_eq!(span.source, 7);
            assert!(span.text.len() <= MAX_QUOTE_BYTES);
            assert!(quote_offset(source, span.text).is_some());
            let start = span.text.as_ptr() as usize - source.as_ptr() as usize;
            assert_eq!(&source[start..start + span.text.len()], span.text);
        }
        let identity = |spans: Vec<EvidenceSpan<'_>>| {
            spans
                .into_iter()
                .map(|span| (span.id, span.source, span.text.to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(identity(spans), identity(candidates(&passages)));
        assert_eq!(sentence_ends("Gain 3.14159. Next."), vec![13, 19]);
    }

    #[test]
    fn long_inputs_are_partitioned_without_normalization_or_word_ids() {
        let source=(0..45).map(|index|format!("Measurement {index}: café remains unchanged at 0.125; its original units remain stated. ")).collect::<String>();
        assert!(source.len() <= MAX_SOURCE_BYTES);
        let spans = candidates(&[ModelPassage {
            id: 1,
            text: &source,
        }]);
        assert!(!spans.is_empty());
        assert!(spans.len() <= MAX_SPANS);
        assert!(
            spans.iter().all(|span| span.text.len() <= MAX_QUOTE_BYTES
                && quote_offset(&source, span.text).is_some())
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text.contains("Measurement 44"))
        );
        assert!(
            spans.len() < 60,
            "candidate ordinals must not be assigned per word"
        );
    }

    #[test]
    fn repeated_ambiguous_quotes_and_duplicate_sources_are_refused() {
        let spans = candidates(&[ModelPassage {
            id: 1,
            text: "Yes.\n\nYes.\n\nUnique.",
        }]);
        assert!(!spans.iter().any(|span| span.text == "Yes."));
        assert!(spans.iter().any(|span| span.text == "Unique."));
        assert!(
            candidates(&[
                ModelPassage {
                    id: 1,
                    text: "First"
                },
                ModelPassage {
                    id: 1,
                    text: "Second"
                }
            ])
            .is_empty()
        );
        assert!(
            candidates(&[ModelPassage {
                id: 0,
                text: "Invalid source"
            }])
            .is_empty()
        );
        assert!(
            candidates(&[ModelPassage {
                id: 1,
                text: &"x".repeat(MAX_SOURCE_BYTES + 1)
            }])
            .is_empty()
        );
    }
}
