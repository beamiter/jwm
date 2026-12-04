//! Captured text positions and conservative relocation within a verified source.

use serde::{Deserialize, Serialize};
use std::ops::Range;

const CONTEXT_BYTES: usize = 64;
const MAX_CANDIDATES: usize = 16;

/// A half-open range in UTF-8 bytes from the start of the source text.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TextRange {
    start: u64,
    end: u64,
}

impl TextRange {
    pub fn as_range(self) -> Option<Range<usize>> {
        Some(usize::try_from(self.start).ok()?..usize::try_from(self.end).ok()?)
    }
}

impl From<Range<usize>> for TextRange {
    fn from(range: Range<usize>) -> Self {
        Self {
            start: range.start as u64,
            end: range.end as u64,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MarkdownHint {
    pub block_id: Option<String>,
    pub heading_path: Vec<String>,
}

/// The immutable selector recorded with a document ID and source version.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TextAnchor {
    range: TextRange,
    quote: String,
    prefix: String,
    suffix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    markdown: Option<MarkdownHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<crate::code_anchors::CodeAnchor>,
}

/// Describes the relationship of the supplied text to the captured source.
/// The caller checks source identity and version before providing the text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceText<'a> {
    /// The text belongs to the captured version of the same source.
    Unchanged(&'a str),
    /// Verified newer or otherwise different version of the same source.
    Updated(&'a str),
    Unavailable(SourceUnavailable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceUnavailable {
    Missing,
    Offline,
    Replaced,
    IdentityConflict,
    Unverified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnchorUnavailable {
    Source(SourceUnavailable),
    InvalidAnchor,
    CapturedRangeMismatch,
    MarkdownBlockUnavailable,
    QuoteNotFound,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnchorResolution {
    Exact(TextRange),
    Updated(TextRange),
    Ambiguous {
        candidates: Vec<TextRange>,
        has_more: bool,
    },
    Unavailable(AnchorUnavailable),
}

impl TextAnchor {
    pub fn capture(text: &str, range: Range<usize>) -> Option<Self> {
        let quote = text.get(range.clone()).filter(|quote| !quote.is_empty())?;
        let prefix_start = text.ceil_char_boundary(range.start.saturating_sub(CONTEXT_BYTES));
        let suffix_end =
            text.floor_char_boundary(range.end.saturating_add(CONTEXT_BYTES).min(text.len()));
        Some(Self {
            quote: quote.to_owned(),
            prefix: text[prefix_start..range.start].to_owned(),
            suffix: text[range.end..suffix_end].to_owned(),
            range: range.into(),
            markdown: None,
            code: None,
        })
    }

    /// Attaches a preexisting Markdown block ID when it contains the selection.
    pub fn capture_markdown(text: &str, range: Range<usize>, hint: MarkdownHint) -> Option<Self> {
        let mut anchor = Self::capture(text, range.clone())?;
        if let Some(id) = &hint.block_id {
            let block = crate::blocks::resolve(text, id).ok()?;
            if range.start < block.start || range.end > block.end {
                return None;
            }
        }
        anchor.markdown = Some(hint);
        Some(anchor)
    }

    pub fn range(&self) -> TextRange {
        self.range
    }

    pub fn quote(&self) -> &str {
        &self.quote
    }

    pub fn markdown_hint(&self) -> Option<&MarkdownHint> {
        self.markdown.as_ref()
    }

    #[cfg(all(target_os = "linux", feature = "local"))]
    pub(crate) fn capture_code(text: &str, code: crate::code_anchors::CodeAnchor) -> Option<Self> {
        let mut anchor = Self::capture(text, code.lines().byte_range(text)?)?;
        anchor.code = Some(code);
        Some(anchor)
    }

    pub fn code(&self) -> Option<&crate::code_anchors::CodeAnchor> {
        self.code.as_ref()
    }

    /// Validates the captured selector's structure before using persisted data.
    pub fn is_valid(&self) -> bool {
        !self.quote.is_empty()
            && self.range.end.checked_sub(self.range.start) == Some(self.quote.len() as u64)
            && self.prefix.len() <= CONTEXT_BYTES
            && self.suffix.len() <= CONTEXT_BYTES
            && self
                .code
                .as_ref()
                .is_none_or(|code| self.markdown.is_none() && code.is_valid())
    }

    pub fn resolve(&self, source: SourceText<'_>) -> AnchorResolution {
        let (text, unchanged) = match source {
            SourceText::Unchanged(text) => (text, true),
            SourceText::Updated(text) => (text, false),
            SourceText::Unavailable(reason) => {
                return AnchorResolution::Unavailable(AnchorUnavailable::Source(reason));
            }
        };
        if !self.is_valid() {
            return AnchorResolution::Unavailable(AnchorUnavailable::InvalidAnchor);
        }
        if !unchanged {
            if self.code.is_some() {
                return AnchorResolution::Unavailable(AnchorUnavailable::CapturedRangeMismatch);
            }
            return self.relocate(text);
        }
        if self
            .code
            .as_ref()
            .is_some_and(|code| code.lines().byte_range(text) != self.range.as_range())
        {
            return AnchorResolution::Unavailable(AnchorUnavailable::CapturedRangeMismatch);
        }
        if self.range.as_range().is_some_and(|range| {
            text.get(range.clone()) == Some(self.quote.as_str())
                && text[..range.start].ends_with(&self.prefix)
                && text[range.end..].starts_with(&self.suffix)
        }) {
            AnchorResolution::Exact(self.range)
        } else {
            AnchorResolution::Unavailable(AnchorUnavailable::CapturedRangeMismatch)
        }
    }

    fn relocate(&self, text: &str) -> AnchorResolution {
        let scope = match self
            .markdown
            .as_ref()
            .and_then(|hint| hint.block_id.as_ref())
        {
            Some(id) => match crate::blocks::resolve(text, id) {
                Ok(block) => block,
                Err(_) => {
                    return AnchorResolution::Unavailable(
                        AnchorUnavailable::MarkdownBlockUnavailable,
                    );
                }
            },
            None => 0..text.len(),
        };
        let (quotes, has_more_quotes) = occurrences(&text[scope.clone()], &self.quote);
        if quotes.is_empty() {
            return AnchorResolution::Unavailable(AnchorUnavailable::QuoteNotFound);
        }
        if quotes.len() == 1 {
            let start = scope.start + quotes[0];
            return AnchorResolution::Updated((start..start + self.quote.len()).into());
        }

        // Full surrounding context can distinguish otherwise identical quotes.
        // The captured byte offset is never evidence of a match in a new version.
        if !self.prefix.is_empty() || !self.suffix.is_empty() {
            let pattern = [
                self.prefix.as_str(),
                self.quote.as_str(),
                self.suffix.as_str(),
            ]
            .concat();
            let start = text.ceil_char_boundary(scope.start.saturating_sub(self.prefix.len()));
            let end = text
                .floor_char_boundary(scope.end.saturating_add(self.suffix.len()).min(text.len()));
            let (matches, has_more) = occurrences(&text[start..end], &pattern);
            let starts_at = start + self.prefix.len();
            if matches.len() == 1 {
                let start = starts_at + matches[0];
                return AnchorResolution::Updated((start..start + self.quote.len()).into());
            }
            if !matches.is_empty() {
                return self.ambiguous(matches, starts_at, has_more);
            }
        }
        self.ambiguous(quotes, scope.start, has_more_quotes)
    }

    fn ambiguous(&self, offsets: Vec<usize>, start: usize, has_more: bool) -> AnchorResolution {
        let candidates = offsets
            .into_iter()
            .map(|offset| {
                let start = start + offset;
                (start..start + self.quote.len()).into()
            })
            .collect();
        AnchorResolution::Ambiguous {
            candidates,
            has_more,
        }
    }
}

fn occurrences(text: &str, query: &str) -> (Vec<usize>, bool) {
    let mut starts = Vec::new();
    let mut offset = 0;
    let step = query.chars().next().unwrap().len_utf8();
    while let Some(found) = text[offset..].find(query) {
        if starts.len() == MAX_CANDIDATES {
            return (starts, true);
        }
        let start = offset + found;
        starts.push(start);
        // Advancing by one character includes overlapping occurrences.
        offset = start + step;
    }
    (starts, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_utf8_selection_and_resolves_the_original_version_at_its_offset() {
        let text = format!("{}证据📝结论{}", "前".repeat(30), "后".repeat(30));
        let start = text.find("证据📝").unwrap();
        let selection = start..start + "证据📝".len();
        let anchor = TextAnchor::capture(&text, selection.clone()).unwrap();
        assert_eq!(anchor.quote(), "证据📝");
        assert_eq!(anchor.range().as_range(), Some(selection.clone()));
        assert_eq!(
            anchor.resolve(SourceText::Unchanged(&text)),
            AnchorResolution::Exact(selection.into())
        );
        assert!(TextAnchor::capture(&text, start + 1..start + 3).is_none());
        assert!(TextAnchor::capture(&text, start..start).is_none());
    }

    #[test]
    fn verified_edits_relocate_without_changing_captured_facts() {
        let anchor = TextAnchor::capture("evidence accepted", 0..8).unwrap();
        assert_eq!(
            anchor.resolve(SourceText::Updated("new evidence accompanied the report")),
            AnchorResolution::Updated((4..12).into())
        );
        assert_eq!(anchor.range().as_range(), Some(0..8));
        assert_eq!(anchor.quote(), "evidence");
        assert_eq!(
            anchor.resolve(SourceText::Unchanged("new evidence accompanied the report")),
            AnchorResolution::Unavailable(AnchorUnavailable::CapturedRangeMismatch)
        );
        assert_eq!(
            anchor.resolve(SourceText::Updated("the selected words were removed")),
            AnchorResolution::Unavailable(AnchorUnavailable::QuoteNotFound)
        );
    }

    #[test]
    fn context_can_relocate_past_earlier_repeated_quotes() {
        let anchor = TextAnchor::capture("前证据后", 3..9).unwrap();
        let text = format!("{}前证据后", "证据、".repeat(MAX_CANDIDATES + 1));
        let start = text.rfind("证据").unwrap();
        assert_eq!(
            anchor.resolve(SourceText::Updated(&text)),
            AnchorResolution::Updated((start..start + "证据".len()).into())
        );
    }

    #[test]
    fn repeated_quotes_remain_ambiguous_even_at_the_capture_offset() {
        let anchor = TextAnchor::capture("left quote right", 5..10).unwrap();
        assert_eq!(
            anchor.resolve(SourceText::Updated("left quote right / left quote right")),
            AnchorResolution::Ambiguous {
                candidates: vec![(5..10).into(), (24..29).into()],
                has_more: false,
            }
        );
        assert_eq!(
            TextAnchor::capture("ana", 0..3)
                .unwrap()
                .resolve(SourceText::Updated("banana")),
            AnchorResolution::Ambiguous {
                candidates: vec![(1..4).into(), (3..6).into()],
                has_more: false,
            }
        );
    }

    #[test]
    fn caps_returned_candidates_without_hiding_ambiguity() {
        let anchor = TextAnchor::capture("a", 0..1).unwrap();
        assert_eq!(
            anchor.resolve(SourceText::Updated(&"a".repeat(MAX_CANDIDATES + 1))),
            AnchorResolution::Ambiguous {
                candidates: (0..MAX_CANDIDATES)
                    .map(|start| (start..start + 1).into())
                    .collect(),
                has_more: true,
            }
        );
    }

    #[test]
    fn does_not_resolve_when_the_source_is_not_verified() {
        let anchor = TextAnchor::capture("evidence", 0..8).unwrap();
        for reason in [
            SourceUnavailable::Missing,
            SourceUnavailable::Offline,
            SourceUnavailable::Replaced,
            SourceUnavailable::IdentityConflict,
            SourceUnavailable::Unverified,
        ] {
            assert_eq!(
                anchor.resolve(SourceText::Unavailable(reason)),
                AnchorResolution::Unavailable(AnchorUnavailable::Source(reason))
            );
        }
    }

    #[test]
    fn markdown_block_scope_keeps_quotes_attached_to_the_intended_block() {
        let id = "0123456789abcdef0123456789abcdef";
        let source = format!("# Heading\n\n<!-- jwm-block-id: {id} -->\nselected quote\n");
        let start = source.find("quote").unwrap();
        let hint = MarkdownHint {
            block_id: Some(id.to_owned()),
            heading_path: vec!["Heading".to_owned()],
        };
        let anchor = TextAnchor::capture_markdown(&source, start..start + 5, hint.clone()).unwrap();
        assert_eq!(anchor.markdown_hint(), Some(&hint));
        assert!(TextAnchor::capture_markdown(&source, 2..9, hint).is_none());

        let updated = format!("selected quote\n\n{source}");
        let expected = updated.rfind("quote").unwrap();
        assert_eq!(
            anchor.resolve(SourceText::Updated(&updated)),
            AnchorResolution::Updated((expected..expected + 5).into())
        );
        assert_eq!(
            anchor.resolve(SourceText::Updated(&format!("{source}\n{source}"))),
            AnchorResolution::Unavailable(AnchorUnavailable::MarkdownBlockUnavailable)
        );
        assert_eq!(
            anchor.resolve(SourceText::Updated(&format!(
                "selected quote\n\n{}",
                source.replace("selected quote", "replacement text")
            ))),
            AnchorResolution::Unavailable(AnchorUnavailable::QuoteNotFound)
        );
    }
}
