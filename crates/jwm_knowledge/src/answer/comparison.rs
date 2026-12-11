use std::ops::Range;

use super::{
    ANCHOR_SOURCES, AnswerError, AnswerPassage, Claim, ClaimDraft, ComparisonEvidence,
    EvidenceContext, GenerationError, LocalOllamaGenerator, MAX_SOURCE_BYTES, MAX_SOURCES,
    ModelPassage, PreparedSources, SemanticPart, VerifiedPassage, plain_ranges_overlap,
    quote_offset, rerank,
};

impl PreparedSources {
    pub(super) fn keep_comparison(
        passages: &mut Vec<VerifiedPassage>,
        supplement: &mut Option<VerifiedPassage>,
        comparisons: Vec<ComparisonEvidence>,
    ) -> Vec<(u32, Range<usize>)> {
        let mut eligible = comparisons.into_iter().filter(|comparison| {
            passages
                .iter()
                .any(|anchor| rerank::same_document(&anchor.location, &comparison.results.location))
        });
        let Some(candidate) = eligible.next() else {
            return Vec::new();
        };
        if eligible.next().is_some()
            || passages
                .iter()
                .any(|p| !matches!(p.location.part(), SemanticPart::Pdf { .. }))
        {
            return Vec::new();
        }
        let proposed = candidate
            .binding
            .iter()
            .chain(std::iter::once(&candidate.results));
        let additional: Vec<_> = proposed
            .clone()
            .filter(|w| bound_range(passages, w).is_none())
            .collect();
        let fits = |passages: &[VerifiedPassage]| {
            passages.len() + additional.len() <= MAX_SOURCES
                && passages.iter().map(|p| p.text.len()).sum::<usize>()
                    + additional.iter().map(|p| p.text.len()).sum::<usize>()
                    <= MAX_SOURCE_BYTES
        };
        let mut packed = passages.clone();
        if !fits(&packed)
            && let Some(binding) = candidate.binding.as_ref()
            && let Some(at) = packed.iter().skip(ANCHOR_SOURCES).position(|prior| {
                prior.location.part().page() == binding.location.part().page()
                    && rerank::same_document(&prior.location, &binding.location)
                    && ordinary_overview(&prior.text, &candidate.pair)
            })
        {
            packed.remove(at + ANCHOR_SOURCES);
        }
        if packed.is_empty() || !fits(&packed) {
            return Vec::new();
        }
        for witness in additional {
            if packed.iter().any(|p| {
                rerank::same_document(&p.location, &witness.location)
                    && plain_ranges_overlap(p.location.part(), witness.location.part())
            }) {
                return Vec::new();
            }
            packed.push(VerifiedPassage {
                location: witness.location.clone(),
                text: witness.text.clone(),
            });
        }
        let Some(witnesses) = proposed
            .map(|w| bound_range(&packed, w))
            .collect::<Option<Vec<_>>>()
        else {
            return Vec::new();
        };
        if supplement.as_ref().is_some_and(|display| {
            packed.len() == MAX_SOURCES
                || packed.iter().map(|p| p.text.len()).sum::<usize>() + display.text.len()
                    > MAX_SOURCE_BYTES
                || packed.iter().any(|p| {
                    rerank::same_document(&p.location, &display.location)
                        && plain_ranges_overlap(p.location.part(), display.location.part())
                })
        }) {
            *supplement = None;
        }
        *passages = packed;
        witnesses
    }

    pub(super) fn unresolved_comparison_version(&self, question: &str, claims: &[Claim]) -> bool {
        if !crate::comparison_evidence::asks_for_single_winner(question) {
            return false;
        }
        // Different versions are a question-scope choice. Same-version
        // contradictory evidence still goes through the ordinary conflict path.
        let mut versions = Vec::new();
        for claim in claims {
            let [citation] = claim.citations() else {
                return false;
            };
            let Some(header) = self.passages.iter().find(|p| {
                rerank::same_document(&p.location, citation.location())
                    && matches!(p.location.part(), SemanticPart::Pdf { page: 1, byte_range } if byte_range.start == 0)
            }) else {
                return false;
            };
            let Some(version) = crate::comparison_evidence::labeled_version(&header.text) else {
                return false;
            };
            if versions.iter().any(|other: &(String, String, u32)| {
                other.0 != version.0 || other.1 != version.1 || other.2 == version.2
            }) {
                return false;
            }
            versions.push(version);
        }
        versions.len() >= 2
    }

    pub(super) fn review_comparison(
        &self,
        context: &EvidenceContext<'_>,
        question: &str,
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Option<Vec<Claim>>, AnswerError> {
        let quotes = self
            .comparison
            .iter()
            .map(|(id, range)| ModelPassage {
                id: *id,
                text: &self.passages[*id as usize - 1].text[range.clone()],
            })
            .collect::<Vec<_>>();
        if quotes.is_empty() {
            return Ok(None);
        }
        let passages = self.scoped_passages();
        match generator.review_qualified_comparison(question, &quotes, &passages, context.cancel) {
            Ok(false) | Err(GenerationError::InvalidOutput | GenerationError::Unavailable(_)) => {
                return Ok(None);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(context)?;
        let drafts = quotes
            .into_iter()
            .map(|quote| ClaimDraft {
                quote: quote.text.to_owned(),
                sources: vec![quote.id],
                focus: None,
            })
            .collect();
        self.claims(drafts).map(Some)
    }
}

fn ordinary_overview(text: &str, pair: &[String; 2]) -> bool {
    let folded = text.to_ascii_lowercase();
    pair.iter().all(|name| folded.contains(name))
        && [
            "our novel contributions",
            "our contributions",
            "this paper proposes",
        ]
        .iter()
        .any(|marker| folded.contains(marker))
        && !["outperforms", "performs better", "beats", "performs worse"]
            .iter()
            .any(|marker| folded.contains(marker))
        && !folded.bytes().any(|byte| byte.is_ascii_digit())
        && !folded.split(|ch: char| !ch.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "no" | "not"
                    | "never"
                    | "only"
                    | "unless"
                    | "except"
                    | "without"
                    | "would"
                    | "could"
                    | "will"
                    | "if"
                    | "when"
                    | "prior"
                    | "previously"
                    | "version"
                    | "revision"
                    | "release"
            )
        })
}

pub(super) fn bound_range(
    passages: &[VerifiedPassage],
    witness: &AnswerPassage,
) -> Option<(u32, Range<usize>)> {
    let range = witness.location.part().byte_range();
    passages.iter().enumerate().find_map(|(at, passage)| {
        if !rerank::same_document(&passage.location, &witness.location)
            || passage.location.part().page() != witness.location.part().page()
        {
            return None;
        }
        let offset = quote_offset(&passage.text, &witness.text)?;
        let start = passage.location.part().byte_range().start;
        (start + offset.start == range.start && start + offset.end == range.end)
            .then_some((at as u32 + 1, offset))
    })
}

#[cfg(test)]
mod tests {
    use super::ordinary_overview;

    #[test]
    fn preserves_overviews_that_qualify_the_available_evidence() {
        let models = ["red".to_owned(), "blue".to_owned()];
        let overview = "Our contributions include Red and Blue for classification.";
        assert!(ordinary_overview(overview, &models));
        assert!(!ordinary_overview(
            &format!("{overview} The released study did not evaluate either model on calibration."),
            &models,
        ));
        assert!(!ordinary_overview(
            &format!("{overview} Red reaches 87%."),
            &models
        ));
        assert!(!ordinary_overview(
            &format!("{overview} This only applies when calibration uses repeated samples."),
            &models,
        ));
    }
}
