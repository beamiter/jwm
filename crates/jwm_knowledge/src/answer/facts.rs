use std::ops::Range;

use crate::{
    fact_evidence::{Request, starts_numbered_section, task_alias},
    semantic_index::FactEvidence,
};

use super::{
    ANCHOR_SOURCES, AnswerError, Claim, ClaimDraft, EvidenceContext, GenerationError,
    LocalOllamaGenerator, MAX_SOURCE_BYTES, MAX_SOURCES, ModelPassage, PreparedSources,
    VerifiedPassage, comparison::bound_range, plain_ranges_overlap, rerank,
};

#[derive(Debug)]
pub(super) struct BoundFact {
    pub(super) source: u32,
    range: Range<usize>,
    review_passage: Option<VerifiedPassage>,
}

impl BoundFact {
    fn included((source, range): (u32, Range<usize>)) -> Self {
        Self {
            source,
            range,
            review_passage: None,
        }
    }
}

impl PreparedSources {
    pub(super) fn keep_fact(
        question: &str,
        passages: &mut Vec<VerifiedPassage>,
        supplement: &mut Option<VerifiedPassage>,
        candidates: Vec<FactEvidence>,
        unavailable: bool,
    ) -> (Option<BoundFact>, bool) {
        let Some(request) = Request::parse(question) else {
            return (None, false);
        };
        let mut eligible = candidates.into_iter().filter(|proof| {
            passages.iter().any(|anchor| {
                rerank::same_document(&anchor.location, &proof.passage.location)
                    && proof.task_binding.as_ref().is_none_or(|(task, alias)| {
                        task_alias(&anchor.text, task)
                            .is_ok_and(|value| value.as_ref() == Some(alias))
                    })
            })
        });
        let Some(proof) = eligible.next() else {
            return (None, unavailable);
        };
        if eligible.next().is_some() {
            return (None, request.ambiguity_can_be_proven(question));
        }
        if let Some(existing) = bound_range(passages, &proof.passage) {
            return (Some(BoundFact::included(existing)), false);
        }
        let witness = proof.passage;
        let overlaps = |p: &VerifiedPassage| {
            rerank::same_document(&p.location, &witness.location)
                && plain_ranges_overlap(p.location.part(), witness.location.part())
        };
        let mut matching = passages.iter().enumerate().filter(|(_, p)| overlaps(p));
        let replacement = match matching.next() {
            None => None,
            Some((index, old))
                if index >= ANCHOR_SOURCES
                    && starts_numbered_section(&witness.text, &request)
                    && matching.next().is_none()
                    && old.location.part().byte_range().end
                        < witness.location.part().byte_range().end
                    && old.location.part().byte_range().start
                        <= witness.location.part().byte_range().start =>
            {
                // A compact complete sentence can replace an optional
                // window cut off within that very sentence.
                Some(index)
            }
            _ => return (None, false),
        };
        let used = passages.iter().map(|p| p.text.len()).sum::<usize>();
        let dropped = replacement.map_or(0, |index| passages[index].text.len());
        let total = used - dropped + witness.text.len();
        let slots = passages.len() + usize::from(replacement.is_none());
        if total > MAX_SOURCE_BYTES || slots > MAX_SOURCES {
            if replacement.is_some() || !request.can_prioritize_result() {
                return (None, false);
            }
            // Review the result in place of additional prose from its own
            // document. Leave the normal answer and display packet intact.
            let alternative = passages
                .iter()
                .enumerate()
                .skip(ANCHOR_SOURCES)
                .filter(|(_, prior)| {
                    matches!(witness.location.part(), super::SemanticPart::Pdf { .. })
                        && matches!(prior.location.part(), super::SemanticPart::Pdf { .. })
                        && rerank::same_document(&prior.location, &witness.location)
                        && used - prior.text.len() + witness.text.len() <= MAX_SOURCE_BYTES
                })
                .min_by_key(|(_, prior)| prior.text.len())
                .map(|(index, _)| index);
            return (
                alternative.map(|index| BoundFact {
                    source: index as u32 + 1,
                    range: 0..witness.text.len(),
                    review_passage: Some(VerifiedPassage {
                        location: witness.location,
                        text: witness.text,
                    }),
                }),
                false,
            );
        }
        if supplement.as_ref().is_some_and(|p| {
            slots == MAX_SOURCES || total + p.text.len() > MAX_SOURCE_BYTES || overlaps(p)
        }) {
            *supplement = None;
        }
        let length = witness.text.len();
        let record = VerifiedPassage {
            location: witness.location,
            text: witness.text,
        };
        let index = if let Some(index) = replacement {
            passages[index] = record;
            index
        } else {
            passages.push(record);
            passages.len() - 1
        };
        (
            Some(BoundFact::included((index as u32 + 1, 0..length))),
            false,
        )
    }

    pub(super) fn review_fact(
        &self,
        context: &EvidenceContext<'_>,
        question: &str,
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Option<Vec<Claim>>, AnswerError> {
        let Some(fact) = &self.fact else {
            return Ok(None);
        };
        let index = fact.source as usize - 1;
        let witness = fact
            .review_passage
            .as_ref()
            .unwrap_or(&self.passages[index]);
        let draft = ClaimDraft {
            quote: witness.text[fact.range.clone()].to_owned(),
            sources: vec![fact.source],
            focus: None,
        };
        let passages = self
            .passages
            .iter()
            .enumerate()
            .map(|(at, stored)| ModelPassage {
                id: at as u32 + 1,
                text: if at == index {
                    &witness.text
                } else {
                    &stored.text
                },
            })
            .collect::<Vec<_>>();
        match generator.review_exact_answer(question, &draft, &passages, context.cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                Ok(None)
            }
            Err(error @ GenerationError::Cancelled) => Err(AnswerError::Model(error)),
            Ok(true) => {
                self.verify(context)?;
                if fact.review_passage.is_none() {
                    return self.claims(vec![draft]).map(Some);
                }
                if context.index.read_located_evidence(
                    context.store,
                    context.space,
                    &witness.location,
                    context.cancel,
                )? != witness.text
                {
                    return Err(AnswerError::CitationExpired);
                }
                Ok(Some(vec![Claim {
                    citations: vec![witness.cite_range(fact.range.clone())?],
                    focus: None,
                    table_field: None,
                    table_calculation: None,
                    table_selection: None,
                    measurement_comparison: None,
                    table_inventory: None,
                }]))
            }
        }
    }
}
