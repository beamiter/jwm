//! Bounded evidence for an explicitly continued procedure on adjacent PDF pages.

use std::ops::Range;

use super::{
    AnswerError, Claim, ClaimDraft, EvidenceContext, Generation, GenerationError,
    LocalOllamaGenerator, MAX_QUOTE_BYTES, PreparedSources, ScopedPassage, SemanticPart,
    VerifiedPassage, rerank,
};

pub(super) struct ProcedureReview<'a> {
    pub question: &'a str,
    pub sources: [u32; 2],
    pub quotations: [&'a str; 2],
    pub continuation_notice: &'a str,
    pub passages: &'a [ScopedPassage<'a>],
}

struct Procedure<'a> {
    opening: Range<usize>,
    remaining: Range<usize>,
    notice: &'a str,
}

impl PreparedSources {
    pub(super) fn complete_pdf_procedure(
        &self,
        context: &EvidenceContext<'_>,
        question: &str,
        initial: &Generation<Vec<Claim>>,
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Option<Vec<Claim>>, AnswerError> {
        let question = question.trim();
        let folded = question.to_ascii_lowercase();
        let Some(request) = folded.strip_prefix("how ") else {
            return Ok(None);
        };
        if !matches!(
            request.split_whitespace().next(),
            Some("do" | "does" | "did" | "is" | "are" | "was" | "were" | "can")
        ) {
            return Ok(None);
        }
        let labels = words(request);
        let mut versions = labels.windows(2).filter(|term| {
            matches!(term[0], "release" | "revision" | "version")
                && term[1].as_bytes().first().is_some_and(u8::is_ascii_digit)
        });
        let requested_version = versions.next();
        if versions.next().is_some() {
            return Ok(None);
        }

        let mut matches = self.passages.iter().enumerate().flat_map(|(i, opening)| {
            self.passages
                .iter()
                .enumerate()
                .filter_map(move |(j, next)| {
                    if !adjacent_pages(opening, next) {
                        return None;
                    }
                    let candidate = procedure(&opening.text, &next.text, requested_version)?;
                    Some((i, j, candidate))
                })
        });
        let Some((i, j, candidate)) = matches.next() else {
            return Ok(None);
        };
        // Multiple possible continuations require scope resolution.
        if matches.next().is_some() {
            return Ok(None);
        }
        let opening = &self.passages[i];
        let remaining = &self.passages[j];
        if let Generation::Ready(claims) = initial {
            // Keep a complete existing answer, or an answer with evidence
            // outside the proposed two blocks.
            if (quoted(claims, opening, candidate.opening.clone())
                && quoted(claims, remaining, candidate.remaining.clone()))
                || claims.iter().flat_map(Claim::citations).any(|citation| {
                    ![
                        (&opening.location, &candidate.opening),
                        (&remaining.location, &candidate.remaining),
                    ]
                    .into_iter()
                    .any(|(location, range)| {
                        citation.location() == location
                            && range.start <= citation.offset.start
                            && citation.offset.end <= range.end
                    })
                })
            {
                return Ok(None);
            }
        }
        if !context.index.is_pdf_page_tail(
            context.store,
            context.space,
            &opening.location,
            context.cancel,
        )? {
            return Ok(None);
        }
        let passages = self.scoped_passages();
        let review = ProcedureReview {
            question,
            sources: [i as u32 + 1, j as u32 + 1],
            quotations: [
                &opening.text[candidate.opening],
                &remaining.text[candidate.remaining],
            ],
            continuation_notice: candidate.notice,
            passages: &passages,
        };
        match generator.review_pdf_procedure(&review, context.cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                return Ok(None);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(context)?;
        let drafts = review
            .sources
            .into_iter()
            .zip(review.quotations)
            .map(|(source, quote)| ClaimDraft {
                quote: quote.to_owned(),
                sources: vec![source],
                focus: None,
            })
            .collect();
        self.claims(drafts).map(Some)
    }
}

fn adjacent_pages(first: &VerifiedPassage, next: &VerifiedPassage) -> bool {
    let (
        SemanticPart::Pdf {
            page: first_page, ..
        },
        SemanticPart::Pdf {
            page: next_page,
            byte_range,
        },
    ) = (first.location.part(), next.location.part())
    else {
        return false;
    };
    byte_range.start == 0
        && first_page.checked_add(1) == Some(*next_page)
        && rerank::same_document(&first.location, &next.location)
}

fn quoted(claims: &[Claim], passage: &VerifiedPassage, range: Range<usize>) -> bool {
    passage.text[range.clone()]
        .char_indices()
        .all(|(offset, ch)| {
            ch.is_whitespace()
                || claims.iter().flat_map(Claim::citations).any(|citation| {
                    citation.location() == &passage.location
                        && citation.offset.contains(&(range.start + offset))
                })
        })
}

fn procedure<'a>(
    opening: &'a str,
    next: &str,
    requested_version: Option<&[&str]>,
) -> Option<Procedure<'a>> {
    let (opening_body, notice) = opening.trim_end().rsplit_once('\n')?;
    let notice = notice.trim();
    let folded_notice = notice.to_ascii_lowercase();
    let notice_words = words(&folded_notice);
    if !(notice_words.ends_with(&["next", "page"])
        || notice_words.ends_with(&["following", "page"]))
        || !notice_words
            .iter()
            .any(|word| matches!(*word, "step" | "continues"))
    {
        return None;
    }
    let (next_heading, next_body) = next.trim_start().split_once('\n')?;
    let next_heading = section_label(next_heading)?;
    let next_words = words(&next_heading);
    let (continued, next_topic) = next_words.split_last()?;
    if *continued != "continued" {
        return None;
    }
    let folded_opening = opening_body.to_ascii_lowercase();
    let opening_words = words(&folded_opening);
    if requested_version.is_some_and(|version| !opening_words.windows(2).any(|w| w == version))
        || next_topic.iter().any(|word| !opening_words.contains(word))
    {
        return None;
    }
    let body = opening_body
        .lines()
        .rev()
        .find_map(|line| {
            let header = section_label(line)?;
            let topic = words(&header);
            let mut distinctive = topic
                .into_iter()
                .filter(|word| {
                    !matches!(
                        *word,
                        "method" | "procedure" | "process" | "sequence" | "steps"
                    )
                })
                .peekable();
            let same_topic =
                distinctive.peek().is_some() && distinctive.all(|word| next_topic.contains(&word));
            same_topic.then_some(line)
        })
        .and_then(|line| opening_body.rsplit_once(line).map(|(_, body)| body))?;
    // Keep both original blocks as independent page-local ranges.
    let first_quote = body.trim();
    let second_quote = next_body.split("\n\n").next()?.trim();
    if first_quote == second_quote
        || [first_quote, second_quote].into_iter().any(|text| {
            text.len() > MAX_QUOTE_BYTES
                || !text.ends_with('.')
                || text.split_whitespace().count() < 5
                || text.lines().any(|line| section_label(line).is_some())
        })
    {
        return None;
    }
    let first_start = opening_body.len() - body.trim_start().len();
    let second_start = next.len() - next_body.trim_start().len();
    Some(Procedure {
        opening: first_start..first_start + first_quote.len(),
        remaining: second_start..second_start + second_quote.len(),
        notice,
    })
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|ch: char| !ch.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect()
}

fn section_label(line: &str) -> Option<String> {
    let (number, label) = line.trim().split_once(' ')?;
    let number = number.trim_end_matches('.');
    let label = label.trim();
    (!number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && (12..=100).contains(&label.len())
        && !label.ends_with(['.', '?', '!', ':'])
        && label.chars().next().is_some_and(char::is_alphabetic))
    .then(|| label.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_parts_and_qualifiers_without_joining_quotes() {
        let first = "Cobalt protocol, release 4\n1 Restoration method\nThe release 4 Cobalt method first verifies stored block checksums.\nThe release 4 restoration sequence continues on the next page.";
        let second = "2 Release 4 restoration continued\nThe release 4 method commits each verified block directly to the final image.\nRelease 4 does not create a temporary image.";
        let witness = procedure(first, second, Some(&["release", "4"])).unwrap();
        assert_eq!(
            &first[witness.opening],
            "The release 4 Cobalt method first verifies stored block checksums."
        );
        assert_eq!(
            &second[witness.remaining],
            second.split_once('\n').unwrap().1
        );
        assert!(procedure(first, second, Some(&["release", "3"])).is_none());
        assert!(
            procedure(
                first,
                &second.replace(
                    "Release 4 restoration continued",
                    "Selenium restoration continued"
                ),
                None
            )
            .is_none()
        );
        assert!(procedure(&first.replace("continues", "figure"), second, None).is_none());
        assert!(procedure(first, second.trim_end_matches('.'), None).is_none());
    }
}
