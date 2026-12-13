use std::ops::Range;

use crate::training_evidence::{Request, explicitly_missing_update, states_encoder_update};

use super::{
    AnswerError, Claim, ClaimDraft, EvidenceContext, Generation, GenerationError,
    LocalOllamaGenerator, MAX_SOURCE_BYTES, MAX_SOURCES, ModelPassage, PreparedSources,
    SemanticPart, VerifiedPassage, comparison::bound_range, plain_ranges_overlap, rerank,
};
use crate::semantic_index::TrainingEvidence;

impl PreparedSources {
    pub(super) fn keep_training(
        passages: &mut Vec<VerifiedPassage>,
        supplement: &mut Option<VerifiedPassage>,
        mut candidates: Vec<TrainingEvidence>,
    ) -> Vec<(u32, Range<usize>)> {
        if candidates.len() != 1 {
            return Vec::new();
        }
        let candidate = candidates.pop().unwrap();
        let pair = candidate.required;
        let related =
            |anchor: &VerifiedPassage| rerank::same_document(&anchor.location, &pair[0].location);
        if !passages.iter().any(related) {
            return Vec::new();
        }
        let mut packed = passages.clone();
        for proof in &pair {
            if bound_range(&packed, proof).is_some() {
                continue;
            }
            if packed
                .iter()
                .filter(|p| related(p))
                .any(|p| plain_ranges_overlap(p.location.part(), proof.location.part()))
            {
                return Vec::new();
            }
            packed.push(VerifiedPassage {
                location: proof.location.clone(),
                text: proof.text.clone(),
            });
        }
        let mut used = packed.iter().map(|p| p.text.len()).sum::<usize>();
        if packed.len() > MAX_SOURCES || used > MAX_SOURCE_BYTES {
            return Vec::new();
        }
        let Some(mut witness) = pair
            .iter()
            .map(|proof| bound_range(&packed, proof))
            .collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        if let Some(binding) = candidate.components {
            let mut located = bound_range(&packed, &binding);
            if located.is_none()
                && packed.len() < MAX_SOURCES
                && used + binding.text.len() <= MAX_SOURCE_BYTES
                && !packed
                    .iter()
                    .filter(|p| related(p))
                    .any(|p| plain_ranges_overlap(p.location.part(), binding.location.part()))
            {
                used += binding.text.len();
                located = Some((packed.len() as u32 + 1, 0..binding.text.len()));
                packed.push(VerifiedPassage {
                    location: binding.location,
                    text: binding.text,
                });
            }
            witness.extend(located);
        }
        if supplement.as_ref().is_some_and(|display| {
            packed.len() == MAX_SOURCES
                || used + display.text.len() > MAX_SOURCE_BYTES
                || packed.iter().filter(|p| related(p)).any(|p| {
                    related(display)
                        && plain_ranges_overlap(p.location.part(), display.location.part())
                })
        }) {
            *supplement = None;
        }
        *passages = packed;
        witness
    }

    pub(super) fn ambiguous_training_sources(&self, question: &str) -> bool {
        let Some(request) = Request::parse(question).filter(|request| request.unqualified) else {
            return false;
        };
        let mut docs = self.passages.iter().filter(|passage| {
            !crate::training_evidence::regimes(&passage.text, &request).is_empty()
        });
        let Some(one) = docs.next() else { return false };
        docs.any(|other| !rerank::same_document(&one.location, &other.location))
    }

    pub(super) fn missing_training_component(&self, question: &str, claims: &[Claim]) -> bool {
        let Some(request) = Request::parse(question) else {
            return false;
        };
        let Some(first) = claims.first().and_then(|claim| claim.citations().first()) else {
            return false;
        };
        if claims
            .iter()
            .any(|claim| states_encoder_update(claim.text()))
            || claims
                .iter()
                .flat_map(Claim::citations)
                .any(|citation| !rerank::same_document(first.location(), citation.location()))
        {
            return false;
        }
        let document = self
            .passages
            .iter()
            .filter(|p| rerank::same_document(first.location(), &p.location));
        if request.study.is_some() && !document.clone().any(|p| {
            matches!(p.location.part(), SemanticPart::Pdf { page: 1, byte_range } if byte_range.start == 0)
                && request.matches_heading(&p.text)
        }) {
            return false;
        }
        document
            .into_iter()
            .any(|passage| explicitly_missing_update(&passage.text, &request))
    }

    pub(super) fn review_training(
        &self,
        context: &EvidenceContext<'_>,
        question: &str,
        initial: Option<&Generation<Vec<Claim>>>,
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Option<Vec<Claim>>, AnswerError> {
        let [(first, _), _, ..] = self.training.as_slice() else {
            return Ok(None);
        };
        let procedure = &self.passages[*first as usize - 1];
        let quotes = self
            .training
            .iter()
            .map(|(id, range)| ModelPassage {
                id: *id,
                text: &self.passages[*id as usize - 1].text[range.clone()],
            })
            .collect::<Vec<_>>();
        match initial {
            None | Some(Generation::InsufficientEvidence) => {}
            Some(Generation::Ready(claims)) => {
                if quotes
                    .iter()
                    .all(|quote| claims.iter().any(|claim| claim.text().contains(quote.text)))
                    || claims.iter().flat_map(Claim::citations).any(|citation| {
                        !rerank::same_document(&procedure.location, citation.location())
                    })
                {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        };
        let passages = self.scoped_passages();
        match generator.review_training_proof(question, &quotes, &passages, context.cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                return Ok(None);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(context)?;
        self.claims(
            quotes
                .iter()
                .copied()
                .enumerate()
                .filter(|(index, _)| *index != 0 || !quotes[1].text.contains(quotes[0].text))
                .map(|(_, quote)| quote)
                .map(|quote| ClaimDraft {
                    quote: quote.text.to_owned(),
                    sources: vec![quote.id],
                    focus: None,
                })
                .collect(),
        )
        .map(Some)
    }
}
