use std::ops::Range;

use super::{
    AnswerError, AnswerPassage, Claim, ClaimDraft, EvidenceContext, Generation, GenerationError,
    LocalOllamaGenerator, MAX_CLAIMS, MAX_SOURCE_BYTES, MAX_SOURCES, ModelPassage, PreparedSources,
    SemanticPart, VerifiedPassage, ordered_evidence, plain_ranges_overlap, quote_offset, rerank,
};

impl PreparedSources {
    pub(super) fn keep_order_witness(
        question: &str,
        passages: &mut Vec<VerifiedPassage>,
        supplement: Option<&VerifiedPassage>,
        witnesses: Vec<AnswerPassage>,
    ) -> Option<(u32, Range<usize>)> {
        if witnesses.is_empty() {
            return None;
        }
        let topic = ordered_evidence::topic(question)?;
        let visible = passages.iter().chain(supplement);
        if visible
            .clone()
            .any(|passage| !matches!(passage.location.part(), SemanticPart::Pdf { .. }))
        {
            return None;
        }
        let mut scoped = witnesses.into_iter().filter(|witness| {
            passages.iter().any(|anchor| {
                rerank::same_document(&anchor.location, &witness.location)
                    && ordered_evidence::matches_anchor(&anchor.text, &witness.text, &topic)
            })
        });
        let witness = scoped.next()?;
        if scoped.next().is_some() {
            return None;
        }
        let part = witness.location.part();
        let range = part.byte_range();
        if let Some(found) = passages.iter().enumerate().find_map(|(at, passage)| {
            let anchor = passage.location.part();
            if anchor.page() == part.page()
                && rerank::same_document(&passage.location, &witness.location)
            {
                let offset = quote_offset(&passage.text, &witness.text)?;
                let start = anchor.byte_range().start;
                if start + offset.start == range.start && start + offset.end == range.end {
                    return Some((at as u32 + 1, offset));
                }
            }
            None
        }) {
            return Some(found);
        }
        if visible.clone().count() == MAX_SOURCES
            || visible
                .clone()
                .map(|passage| passage.text.len())
                .sum::<usize>()
                + witness.text.len()
                > MAX_SOURCE_BYTES
            || visible.into_iter().any(|passage| {
                rerank::same_document(&passage.location, &witness.location)
                    && plain_ranges_overlap(passage.location.part(), part)
            })
        {
            return None;
        }
        let local = 0..witness.text.len();
        passages.push(VerifiedPassage {
            location: witness.location,
            text: witness.text,
        });
        Some((passages.len() as u32, local))
    }

    pub(super) fn complete_ordered_answer(
        &self,
        context: &EvidenceContext<'_>,
        question: &str,
        initial: &Generation<Vec<Claim>>,
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Option<Vec<Claim>>, AnswerError> {
        let Some((source, range)) = &self.order_witness else {
            return Ok(None);
        };
        let evidence = &self.passages[*source as usize - 1];
        let quote = &evidence.text[range.clone()];
        let retained = match initial {
            Generation::InsufficientEvidence => &[][..],
            Generation::Ready(claims)
                if claims.len() < MAX_CLAIMS
                    && claims.iter().all(|claim| {
                        claim.table_field().is_none()
                            && !claim.text().contains(quote)
                            && claim.citations().iter().all(|citation| {
                                rerank::same_document(citation.location(), &evidence.location)
                            })
                    }) =>
            {
                claims.as_slice()
            }
            _ => return Ok(None),
        };
        let draft = ClaimDraft {
            quote: quote.to_owned(),
            sources: vec![*source],
            focus: None,
        };
        let passages = self
            .passages
            .iter()
            .enumerate()
            .map(|(at, passage)| ModelPassage {
                id: at as u32 + 1,
                text: &passage.text,
            })
            .collect::<Vec<_>>();
        match generator.review_exact_answer(question, &draft, &passages, context.cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                return Ok(None);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(context)?;
        let mut claims = self.claims(vec![draft])?;
        claims.extend(
            retained
                .iter()
                .filter(|claim| {
                    !claim.citations().iter().all(|citation| {
                        citation.location() == &evidence.location
                            && range.start <= citation.offset.start
                            && citation.offset.end <= range.end
                    })
                })
                .cloned(),
        );
        Ok(Some(claims))
    }
}
