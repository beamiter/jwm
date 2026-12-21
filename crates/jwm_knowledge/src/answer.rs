//! Opt-in extractive answers and draft metadata backed by verified sources.

mod category_inventory;
mod comparison;
mod decimal;
mod facts;
mod measurement;
mod ollama;
mod openai;
mod ordered;
mod pdf_procedure;
mod rerank;
mod table_lookup;
mod training;

use std::{collections::HashSet, fmt, ops::Range};

use jwm_file_core::Cancellation;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    comparison_evidence,
    count_evidence::{
        CountTarget, contradicts_named_count, find_count_clause, has_named_count_conflict,
        is_missing_count_answer,
    },
    enumeration::{
        contains_topic, find_enumeration, list_condition, list_topic, matches_list_condition,
        topic_sentence,
    },
    evaluation_criterion,
    measurement_pair::unresolved_measurement_pair,
    ordered_evidence,
    semantic_index::{
        AnswerPassage, AnswerPassages, ComparisonEvidence, EvidenceLocator, HybridSearch,
        SemanticEvidence, SemanticIndex, SemanticPart, plain_ranges_overlap,
    },
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndexError},
};

pub use category_inventory::{InventoryEntry, TableInventory};
pub use measurement::{MeasurementComparison, MeasurementOperand, MeasurementRelation};
pub use ollama::{
    LocalOllamaGenerator, LocalOllamaModelInfo, SynthesisOutcome, SynthesisTurn,
    discover_local_models,
};
pub use openai::{OpenAiCompatGenerator, discover_openai_models};
pub use rerank::LocalReranker;

pub const SYNTHESIS_MAX_SOURCES: usize = 16;
pub const SYNTHESIS_MAX_SOURCE_BYTES: usize = 24_000;
const SYNTHESIS_CHUNK_BYTES: usize = 1_600;

const MAX_SOURCES: usize = 6;
// Reserve the first half of the evidence slots for separate ranked documents.
// Additional slots can surface another relevant passage from the same file.
const ANCHOR_SOURCES: usize = MAX_SOURCES / 2;
const MAX_CANDIDATES: usize = 24;
const MAX_QUESTION_BYTES: usize = 512;
const MAX_SOURCE_BYTES: usize = 4_800;
const MAX_RESPONSE_BYTES: usize = 24 * 1024;
const MAX_QUOTE_BYTES: usize = 600;
const MAX_CLAIMS: usize = 6;
const MAX_CITATIONS: usize = 3;
const MAX_TAGS: usize = 8;
const MAX_TAG_BYTES: usize = 72;

#[derive(Debug)]
pub enum AnswerError {
    Evidence(TextIndexError),
    Model(GenerationError),
    InvalidQuestion,
    InvalidAnswer,
    CitationExpired,
}

impl fmt::Display for AnswerError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Evidence(error) => error.fmt(out),
            Self::Model(error) => error.fmt(out),
            Self::InvalidQuestion => out.write_str("Enter a nonempty question within the limit"),
            Self::InvalidAnswer => {
                out.write_str("The model output did not match the verified evidence")
            }
            Self::CitationExpired => {
                out.write_str("The cited passage no longer matches the original source")
            }
        }
    }
}

impl std::error::Error for AnswerError {}

impl From<TextIndexError> for AnswerError {
    fn from(error: TextIndexError) -> Self {
        Self::Evidence(error)
    }
}

#[derive(Debug)]
pub enum GenerationError {
    Cancelled,
    Unavailable(&'static str),
    InvalidOutput,
}

impl fmt::Display for GenerationError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => out.write_str("Generation was cancelled"),
            Self::Unavailable(reason) => out.write_str(reason),
            Self::InvalidOutput => out.write_str("The local model returned an invalid response"),
        }
    }
}

impl std::error::Error for GenerationError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GenerationTask<'a> {
    Answer { question: &'a str },
    SuggestMetadata,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ModelPassage<'a> {
    pub id: u32,
    pub text: &'a str,
}

/// A caller explicitly selects a local generator. It receives only bounded
/// source text and request-local ordinal numbers.
pub trait LocalGenerator {
    fn generate(
        &mut self,
        task: GenerationTask<'_>,
        passages: &[ModelPassage<'_>],
        cancel: &Cancellation,
    ) -> Result<String, GenerationError>;

    /// Layout markers follow passage order and identify PDF prose that may
    /// contain printed word breaks. Generators can keep their normal path.
    fn generate_with_pdf_layout(
        &mut self,
        task: GenerationTask<'_>,
        passages: &[ModelPassage<'_>],
        _pdf_layout: &[bool],
        cancel: &Cancellation,
    ) -> Result<String, GenerationError> {
        self.generate(task, passages, cancel)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Generation<T> {
    NoModel,
    NoEvidence,
    InsufficientEvidence,
    /// The checked passages report potentially incompatible answers.
    /// Every quotation is grounded in its original source.
    ConflictingEvidence(Vec<Claim>),
    Ready(T),
}

enum Validated<T> {
    Ready(T),
    Insufficient,
    Conflicting(Vec<Claim>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedPassage {
    location: EvidenceLocator,
    text: String,
}

impl VerifiedPassage {
    pub fn location(&self) -> &EvidenceLocator {
        &self.location
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    fn cite_range(&self, offset: Range<usize>) -> Result<Citation, AnswerError> {
        let quote = self
            .text
            .get(offset.clone())
            .ok_or(AnswerError::InvalidAnswer)?;
        if quote.trim().is_empty() || quote.len() > MAX_QUOTE_BYTES {
            return Err(AnswerError::InvalidAnswer);
        }
        Ok(Citation {
            version: 1,
            passage: self.location.clone(),
            offset,
            digest: digest(&self.text),
            quote: quote.to_owned(),
        })
    }
}

/// An exact quote that can be serialized independently of a search snapshot.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Citation {
    version: u8,
    passage: EvidenceLocator,
    offset: Range<usize>,
    digest: [u8; 32],
    quote: String,
}

impl Citation {
    pub fn location(&self) -> &EvidenceLocator {
        &self.passage
    }

    pub fn quote(&self) -> &str {
        &self.quote
    }

    /// Byte range in the source text or the recorded text view of a PDF page.
    pub fn byte_range(&self) -> Option<Range<usize>> {
        let part = self.passage.part().byte_range();
        if self.version != 1
            || self.quote.is_empty()
            || self.quote.len() > MAX_QUOTE_BYTES
            || self.offset.end.checked_sub(self.offset.start) != Some(self.quote.len())
        {
            return None;
        }
        let start = part.start.checked_add(self.offset.start)?;
        let end = part.start.checked_add(self.offset.end)?;
        (end <= part.end).then_some(start..end)
    }

    /// Highlight range within the surrounding passage returned by `read`.
    pub fn quote_range_in_passage(&self) -> Option<Range<usize>> {
        self.byte_range()?;
        Some(self.offset.clone())
    }

    /// Reread the verified surrounding passage for this quote.
    pub fn read(
        &self,
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        cancel: &Cancellation,
    ) -> Result<String, AnswerError> {
        self.byte_range().ok_or(AnswerError::CitationExpired)?;
        let text = index.read_located_evidence(store, space, &self.passage, cancel)?;
        if text.get(self.offset.clone()) != Some(self.quote()) || digest(&text) != self.digest {
            return Err(AnswerError::CitationExpired);
        }
        Ok(text)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claim {
    citations: Vec<Citation>,
    focus: Option<Range<usize>>,
    table_field: Option<TableField>,
    table_calculation: Option<TableCalculation>,
    table_selection: Option<TableSelection>,
    measurement_comparison: Option<MeasurementComparison>,
    table_inventory: Option<TableInventory>,
}

/// Original visible labels for a value resolved in an aligned PDF table.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableField {
    pub row: String,
    pub column: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_group: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TableOperation {
    Difference,
    Subtract,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TableCalculationUnit {
    PercentagePoints,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableOperand {
    pub table: u32,
    pub field: TableField,
    pub value: String,
}

/// A computed value, separate from the original quotations that support it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableCalculation {
    pub operation: TableOperation,
    pub operands: [TableOperand; 2],
    pub result: String,
    pub unit: Option<TableCalculationUnit>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TableExtremumKind {
    Maximum,
    Minimum,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TableSelectionScope {
    WholeColumn,
    NamedValues,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct TableSelectionPart {
    pub page: u32,
    pub rows: usize,
}

/// Comparison shared by all winning claims. Each claim quotes one original cell.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableSelection {
    pub operation: TableExtremumKind,
    pub table: u32,
    pub scope: TableSelectionScope,
    pub compared: usize,
    pub winners: usize,
    /// Physical pages and counted rows of a verified multipart table.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<TableSelectionPart>,
}

impl Claim {
    /// Claim text is an exact quote from the verified source. A table lookup
    /// supplies its original row and column labels separately.
    pub fn text(&self) -> &str {
        self.citations[0].quote()
    }

    pub fn citations(&self) -> &[Citation] {
        &self.citations
    }

    /// A concise display excerpt from the original verified quotation.
    pub fn focused_text(&self) -> Option<&str> {
        self.text().get(self.focus.clone()?)
    }

    /// Byte range of the display excerpt inside the full original quotation.
    pub fn focus_range_in_quote(&self) -> Option<Range<usize>> {
        self.focus.clone()
    }

    pub fn table_field(&self) -> Option<&TableField> {
        self.table_field.as_ref()
    }

    pub fn table_calculation(&self) -> Option<&TableCalculation> {
        self.table_calculation.as_ref()
    }

    pub fn table_selection(&self) -> Option<&TableSelection> {
        self.table_selection.as_ref()
    }

    pub fn measurement_comparison(&self) -> Option<&MeasurementComparison> {
        self.measurement_comparison.as_ref()
    }

    pub fn table_inventory(&self) -> Option<&TableInventory> {
        self.table_inventory.as_ref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SuggestedTag {
    pub tag: String,
    pub citation: Citation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Suggestions {
    pub summary: Vec<Claim>,
    pub tags: Vec<SuggestedTag>,
}

#[derive(Debug)]
pub struct PreparedSources {
    passages: Vec<VerifiedPassage>,
    supplement: Option<VerifiedPassage>,
    order_witness: Option<(u32, Range<usize>)>,
    comparison: Vec<(u32, Range<usize>)>,
    training: Vec<(u32, Range<usize>)>,
    fact: Option<facts::BoundFact>,
    fact_scope_unresolved: bool,
}

struct EvidenceContext<'a> {
    index: &'a SemanticIndex<'a>,
    store: &'a Store,
    space: SpaceId,
    cancel: &'a Cancellation,
}

#[derive(Serialize)]
struct ScopedPassage<'a> {
    id: u32,
    document: u32,
    text: &'a str,
}

struct ScopedCountReview<'a> {
    question: &'a str,
    quote: &'a str,
    source: u32,
    definition: ScopedPassage<'a>,
    passages: &'a [ScopedPassage<'a>],
}

struct ScopedListReview<'a> {
    question: &'a str,
    quote: &'a str,
    source: u32,
    item_count: usize,
    scope: ModelPassage<'a>,
    passages: &'a [ScopedPassage<'a>],
}

impl PreparedSources {
    pub fn passages(&self) -> &[VerifiedPassage] {
        &self.passages
    }

    /// One-based position of the additional source for manual inspection.
    pub fn reserve_source_id(&self) -> Option<u32> {
        self.supplement
            .as_ref()
            .map(|_| self.passages.len() as u32 + 1)
    }

    /// Checked sources for the reader, including any supplemental passage.
    pub fn display_passages(&self) -> impl Iterator<Item = &VerifiedPassage> {
        self.passages.iter().chain(self.supplement.iter())
    }

    /// Use `query` to select supporting passages from the scoped search hits.
    pub fn from_search(
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        query: &str,
        search: &HybridSearch,
        cancel: &Cancellation,
    ) -> Result<Self, AnswerError> {
        Self::from_hits(
            index,
            store,
            space,
            query,
            &search.page.search.hits,
            &search.evidence,
            cancel,
        )
    }

    /// Prepare a bounded window of the existing ranked, scoped search hits.
    pub fn from_hits(
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        query: &str,
        hits: &[TextHit],
        evidence: &[SemanticEvidence],
        cancel: &Cancellation,
    ) -> Result<Self, AnswerError> {
        validate_question(query)?;
        let (authorization, _) = store
            .root_authorization(space)
            .map_err(TextIndexError::from)?;
        let (text, terms) = crate::text_index::answer_query(query, MAX_QUESTION_BYTES)?;
        let mut passages = Vec::<VerifiedPassage>::new();
        let mut alternatives = Vec::<(AnswerPassage, bool)>::new();
        let mut reserve = Vec::<AnswerPassage>::new();
        let mut pending_completions = Vec::new();
        let mut order_witnesses = Vec::new();
        let mut comparisons = Vec::new();
        let scoped_training = crate::training_evidence::Request::parse(&text)
            .is_some_and(|request| hits.len() == 1 || request.study.is_some());
        let mut training_proofs = Vec::new();
        let mut fact_proofs = Vec::new();
        let mut unavailable_fact = false;
        let mut received = 0;
        let mut seen = HashSet::new();
        let mut used = 0;
        for hit in hits.iter().take(MAX_CANDIDATES) {
            check_active(cancel)?;
            if !seen.insert(hit.path()) {
                continue;
            }
            let semantic = evidence.iter().find(|evidence| {
                evidence.hit().root() == hit.root()
                    && evidence.hit().relative_path() == hit.relative_path()
            });
            let Some(AnswerPassages {
                primary,
                supplements,
                reserve: extra,
                ordered,
                comparisons: compared,
                training,
                facts,
                fact_unavailable,
                completions,
            }) = index.answer_passages(store, space, hit, (&text, &terms), semantic, cancel)?
            else {
                continue;
            };
            received += 1;
            if passages.len() < ANCHOR_SOURCES && used + primary.text.len() <= MAX_SOURCE_BYTES {
                used += primary.text.len();
                passages.push(VerifiedPassage {
                    location: primary.location,
                    text: primary.text,
                });
            } else {
                alternatives.push((primary, true));
            }
            alternatives.extend(supplements.into_iter().map(|evidence| (evidence, false)));
            reserve.extend(extra);
            pending_completions.extend(completions);
            order_witnesses.extend(ordered);
            comparisons.extend(compared);
            fact_proofs.extend(facts);
            unavailable_fact |= fact_unavailable;
            if scoped_training {
                training_proofs.extend(training);
            }
            if received == MAX_SOURCES {
                break;
            }
        }
        if alternatives.iter().any(|(_, independent)| !independent) {
            alternatives.sort_by_key(|(evidence, independent)| {
                std::cmp::Reverse((evidence.matched_terms, *independent))
            });
        }
        // Once all ranked documents have anchors, keep a verified table
        // before filling the remaining budget with extra prose from them.
        if alternatives.iter().all(|(_, independent)| !independent)
            && let Some(table) = alternatives.iter().position(|(evidence, _)| {
                evidence.location.part().table_index().is_some()
                    && used + evidence.text.len() <= MAX_SOURCE_BYTES
            })
        {
            alternatives[..=table].rotate_right(1);
        }
        for (evidence, _) in alternatives {
            check_active(cancel)?;
            if passages.len() == MAX_SOURCES {
                break;
            }
            if used + evidence.text.len() <= MAX_SOURCE_BYTES {
                used += evidence.text.len();
                passages.push(VerifiedPassage {
                    location: evidence.location,
                    text: evidence.text,
                });
            }
        }
        // Use leftover space for one disjoint prose passage after the ranked
        // anchors and supplements are packed.
        let mut supplement = if passages.len() < MAX_SOURCES
            && passages
                .iter()
                .all(|passage| passage.location.part().table_index().is_none())
            && let Some(extra) = reserve
                .into_iter()
                .find(|passage| passage.text.len() <= MAX_SOURCE_BYTES - used)
        {
            check_active(cancel)?;
            Some(VerifiedPassage {
                location: extra.location,
                text: extra.text,
            })
        } else {
            None
        };
        if passages
            .iter()
            .all(|passage| passage.location.part().table_index().is_none())
        {
            used += supplement.as_ref().map_or(0, |extra| extra.text.len());
            pending_completions.sort_by_key(|completion| {
                completion
                    .text
                    .len()
                    .saturating_sub(completion.original.part().byte_range().len())
            });
            for completion in pending_completions {
                check_active(cancel)?;
                let Some(position) = passages
                    .iter()
                    .position(|passage| passage.location == completion.original)
                else {
                    continue;
                };
                let updated_size = used - passages[position].text.len() + completion.text.len();
                if updated_size > MAX_SOURCE_BYTES {
                    continue;
                }
                let others = passages
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != position)
                    .map(|(_, passage)| passage)
                    .chain(supplement.iter());
                if others.into_iter().any(|passage| {
                    let a = &passage.location;
                    let b = &completion.updated;
                    a.root_path() == b.root_path()
                        && a.relative_path() == b.relative_path()
                        && plain_ranges_overlap(a.part(), b.part())
                }) {
                    continue;
                }
                used = updated_size;
                passages[position] = VerifiedPassage {
                    location: completion.updated,
                    text: completion.text,
                };
            }
        }
        let column = passages
            .iter()
            .map(|passage| (&passage.location, passage.text.as_str()))
            .collect::<Vec<_>>();
        if let Some((index, location, text)) =
            index.prefer_pdf_column(store, space, &text, &terms, &column, cancel)?
        {
            passages[index] = VerifiedPassage { location, text };
        }
        let comparison = Self::keep_comparison(&mut passages, &mut supplement, comparisons);
        let training = Self::keep_training(&mut passages, &mut supplement, training_proofs);
        let (fact, fact_scope_unresolved) = Self::keep_fact(
            &text,
            &mut passages,
            &mut supplement,
            fact_proofs,
            unavailable_fact,
        );
        let order_witness =
            Self::keep_order_witness(&text, &mut passages, supplement.as_ref(), order_witnesses);
        if store
            .root_authorization(space)
            .map_err(TextIndexError::from)?
            .0
            != authorization
        {
            return Err(TextIndexError::RootNotAuthorized.into());
        }
        Ok(Self {
            passages,
            supplement,
            order_witness,
            comparison,
            training,
            fact,
            fact_scope_unresolved,
        })
    }

    pub fn answer(
        &self,
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        question: &str,
        generator: Option<&mut dyn LocalGenerator>,
        cancel: &Cancellation,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
        validate_question(question)?;
        let task = GenerationTask::Answer {
            question: question.trim(),
        };
        let context = EvidenceContext {
            index,
            store,
            space,
            cancel,
        };
        if let Some(answer) = category_inventory::answer(self, &context, question)? {
            return Ok(answer);
        }
        if let Some(answer) = table_lookup::answer(self, &context, question)? {
            return Ok(answer);
        }
        if let Some(answer) = measurement::answer(self, &context, question)? {
            return Ok(answer);
        }
        self.run(context, task, generator, |output| {
            let draft: AnswerDraft = parse(output)?;
            let claims = self.claims(draft.claims)?;
            match draft.assessment {
                None => Ok(if claims.is_empty() {
                    Validated::Insufficient
                } else {
                    Validated::Ready(claims)
                }),
                Some(AnswerAssessment::Supported) if !claims.is_empty() => {
                    if claims.len() > 1
                        && has_named_count_conflict(question, claims.iter().map(Claim::text))
                    {
                        return Ok(Validated::Conflicting(claims));
                    }
                    if is_missing_count_answer(question, claims.iter().map(Claim::text)) {
                        return Ok(Validated::Insufficient);
                    }
                    if unresolved_measurement_pair(question, claims.iter().map(Claim::text)) {
                        return Ok(Validated::Insufficient);
                    }
                    if comparison_evidence::missing_single_overall(
                        question,
                        claims.iter().map(Claim::text),
                    ) {
                        return Ok(Validated::Insufficient);
                    }

                    if self.missing_training_component(question, &claims) {
                        return Ok(Validated::Insufficient);
                    }
                    Ok(Validated::Ready(claims))
                }
                Some(AnswerAssessment::Insufficient) if claims.is_empty() => {
                    Ok(Validated::Insufficient)
                }
                Some(AnswerAssessment::Conflicting) if claims.len() >= 2 => {
                    if self.unresolved_comparison_version(question, &claims) {
                        return Ok(Validated::Insufficient);
                    }
                    Ok(Validated::Conflicting(claims))
                }
                _ => Err(AnswerError::InvalidAnswer),
            }
        })
    }

    /// Answer from the prepared passages. When the local model declines a
    /// count question, the ranked hits can supply a verified scope definition.
    pub fn answer_with_ranked_hits(
        &self,
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        request: (&str, &[TextHit]),
        generator: Option<&mut LocalOllamaGenerator>,
        cancel: &Cancellation,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
        let (question, hits) = request;
        let Some(generator) = generator else {
            return self.answer(index, store, space, question, None, cancel);
        };
        // A complete inventory takes priority over a prose example.
        if (self.fact.is_some() || self.fact_scope_unresolved)
            && let Some(answer) = category_inventory::answer(
                self,
                &EvidenceContext {
                    index,
                    store,
                    space,
                    cancel,
                },
                question,
            )?
        {
            return Ok(answer);
        }
        if self.fact_scope_unresolved || hits.len() > 1 && self.ambiguous_training_sources(question)
        {
            self.verify(&EvidenceContext {
                index,
                store,
                space,
                cancel,
            })?;
            return Ok(Generation::InsufficientEvidence);
        }
        let selected_training = hits.len() == 1 && !self.training.is_empty();
        if selected_training
            && let Some(claims) = self.review_training(
                &EvidenceContext {
                    index,
                    store,
                    space,
                    cancel,
                },
                question.trim(),
                None,
                generator,
            )?
        {
            return Ok(Generation::Ready(claims));
        }
        if let Some(claims) = self.review_fact(
            &EvidenceContext {
                index,
                store,
                space,
                cancel,
            },
            question.trim(),
            generator,
        )? {
            return Ok(Generation::Ready(claims));
        }
        // A table answer can return before invoking the provider. Clear any
        // decision from the preceding question before calling the usual path.
        generator.take_empty_refusal();
        let initial = self.answer(index, store, space, question, Some(generator), cancel)?;
        let empty_refusal = generator.take_empty_refusal();
        if let Some(claims) = self.complete_ordered_answer(
            &EvidenceContext {
                index,
                store,
                space,
                cancel,
            },
            question.trim(),
            &initial,
            generator,
        )? {
            return Ok(Generation::Ready(claims));
        }
        if matches!(
            initial,
            Generation::Ready(_) | Generation::InsufficientEvidence
        ) && let Some(claims) = self.complete_pdf_procedure(
            &EvidenceContext {
                index,
                store,
                space,
                cancel,
            },
            question,
            &initial,
            generator,
        )? {
            return Ok(Generation::Ready(claims));
        }
        if matches!(initial, Generation::InsufficientEvidence)
            && let Some(subject) = evaluation_criterion::subject(question)
        {
            let passages = self.scoped_passages();
            let mut candidates =
                self.passages
                    .iter()
                    .zip(&passages)
                    .filter_map(|(passage, scope)| {
                        if scope.document != 1
                            || !matches!(passage.location.part(), SemanticPart::Pdf { .. })
                        {
                            return None;
                        }
                        let quote = evaluation_criterion::proof(scope.text, &subject)?;
                        quote_offset(scope.text, quote)?;
                        Some(ModelPassage {
                            id: scope.id,
                            text: quote,
                        })
                    });
            if let Some(candidate) = candidates.next()
                && candidates.next().is_none()
            {
                match generator.review_evaluation_criterion(
                    question.trim(),
                    candidate,
                    &passages,
                    cancel,
                ) {
                    Ok(true) => {
                        self.verify(&EvidenceContext {
                            index,
                            store,
                            space,
                            cancel,
                        })?;
                        return Ok(Generation::Ready(self.claims(vec![ClaimDraft {
                            quote: candidate.text.to_owned(),
                            sources: vec![candidate.id],
                            focus: None,
                        }])?));
                    }
                    Err(error @ GenerationError::Cancelled) => {
                        return Err(AnswerError::Model(error));
                    }
                    Ok(false)
                    | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {}
                }
            }
        }
        if matches!(initial, Generation::InsufficientEvidence)
            && let Some(claims) = self.review_comparison(
                &EvidenceContext {
                    index,
                    store,
                    space,
                    cancel,
                },
                question.trim(),
                generator,
            )?
        {
            return Ok(Generation::Ready(claims));
        }
        if !selected_training
            && let Some(claims) = self.review_training(
                &EvidenceContext {
                    index,
                    store,
                    space,
                    cancel,
                },
                question.trim(),
                Some(&initial),
                generator,
            )?
        {
            return Ok(Generation::Ready(claims));
        }
        if !empty_refusal || !matches!(initial, Generation::InsufficientEvidence) {
            return Ok(initial);
        }
        let (text, _) = crate::text_index::answer_query(question, MAX_QUESTION_BYTES)?;
        let Some(target) = CountTarget::parse(&text) else {
            return self.recover_scoped_list(
                EvidenceContext {
                    index,
                    store,
                    space,
                    cancel,
                },
                (question.trim(), &text),
                generator,
            );
        };
        if !self.passages.iter().any(|passage| {
            matches!(
                passage.location.part(),
                SemanticPart::Pdf { .. } | SemanticPart::PdfColumn { .. }
            ) && target.matches(&passage.text)
        }) {
            return Ok(initial);
        }
        let Some(definition) = index.scope_definition(store, space, &text, hits, cancel)? else {
            return Ok(initial);
        };

        let passages = self
            .passages
            .iter()
            .enumerate()
            .filter(|(_, passage)| rerank::same_document(&passage.location, &definition.location))
            .map(|(position, passage)| (position as u32 + 1, passage.text.as_str()));
        let Some(clause) = find_count_clause(&text, passages) else {
            return Ok(initial);
        };
        if contradicts_named_count(
            &text,
            clause.quote,
            self.passages.iter().map(|passage| passage.text.as_str()),
        ) {
            return Ok(initial);
        }
        let Some(position) = clause.source.checked_sub(1).map(|source| source as usize) else {
            return Ok(initial);
        };
        let Some(passage) = self.passages.get(position) else {
            return Ok(initial);
        };
        let source = &passage.location;
        if passage.text.get(clause.range_in_passage) != Some(clause.quote) {
            return Ok(initial);
        }
        if !matches!(
            source.part(),
            SemanticPart::Pdf { .. } | SemanticPart::PdfColumn { .. }
        ) {
            return Ok(initial);
        }
        let passages = self.scoped_passages();
        let review = ScopedCountReview {
            question: question.trim(),
            quote: clause.quote,
            source: clause.source,
            definition: ScopedPassage {
                id: passages.len() as u32 + 1,
                document: passages[position].document,
                text: &definition.text,
            },
            passages: &passages,
        };
        match generator.review_scoped_count(&review, cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                return Ok(initial);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(&EvidenceContext {
            index,
            store,
            space,
            cancel,
        })?;
        if index.read_located_evidence(store, space, &definition.location, cancel)?
            != definition.text
        {
            return Err(AnswerError::CitationExpired);
        }
        Ok(Generation::Ready(self.claims(vec![ClaimDraft {
            quote: clause.quote.to_owned(),
            sources: vec![clause.source],
            focus: None,
        }])?))
    }

    fn recover_scoped_list(
        &self,
        context: EvidenceContext<'_>,
        question: (&str, &str),
        generator: &mut LocalOllamaGenerator,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
        let (question, text) = question;
        let Some(topic) = list_topic(text) else {
            return Ok(Generation::InsufficientEvidence);
        };
        let passages = self.scoped_passages();
        // A specific topic must be witnessed in only one prepared document.
        // Other documents remain available to the contradiction review.
        let mut matching = passages.iter().filter(|p| contains_topic(p.text, &topic));
        let Some(witness) = matching.next() else {
            return Ok(Generation::InsufficientEvidence);
        };
        if matching.any(|p| p.document != witness.document) {
            return Ok(Generation::InsufficientEvidence);
        }
        let same_document = || passages.iter().filter(|p| p.document == witness.document);
        let Some(list) = find_enumeration(text, same_document().map(|p| (p.id, p.text))) else {
            return Ok(Generation::InsufficientEvidence);
        };
        let condition = list_condition(text);
        if condition
            .as_deref()
            .is_some_and(|condition| !matches_list_condition(list.sentence, condition))
        {
            return Ok(Generation::InsufficientEvidence);
        }
        let position = list.source as usize - 1;
        if list.sentence.len() > MAX_QUOTE_BYTES
            || list.item_ranges.len() != list.count
            || !matches!(
                self.passages[position].location.part(),
                SemanticPart::Pdf { .. } | SemanticPart::PdfColumn { .. }
            )
        {
            return Ok(Generation::InsufficientEvidence);
        }
        let Some(scope) = same_document().find_map(|p| {
            topic_sentence(p.text, &topic, condition.as_deref())
                .map(|text| ModelPassage { id: p.id, text })
        }) else {
            return Ok(Generation::InsufficientEvidence);
        };
        let review = ScopedListReview {
            question,
            quote: list.sentence,
            source: list.source,
            item_count: list.count,
            scope,
            passages: &passages,
        };
        match generator.review_scoped_list(&review, context.cancel) {
            Ok(false) | Err(GenerationError::Unavailable(_) | GenerationError::InvalidOutput) => {
                return Ok(Generation::InsufficientEvidence);
            }
            Err(error @ GenerationError::Cancelled) => return Err(AnswerError::Model(error)),
            Ok(true) => {}
        }
        self.verify(&context)?;
        Ok(Generation::Ready(self.claims(vec![ClaimDraft {
            quote: list.sentence.to_owned(),
            sources: vec![list.source],
            focus: None,
        }])?))
    }

    fn scoped_passages(&self) -> Vec<ScopedPassage<'_>> {
        let mut documents: Vec<&EvidenceLocator> = Vec::new();
        self.passages
            .iter()
            .enumerate()
            .map(|(position, passage)| {
                let document = documents
                    .iter()
                    .position(|other| rerank::same_document(other, &passage.location))
                    .unwrap_or_else(|| {
                        documents.push(&passage.location);
                        documents.len() - 1
                    });
                ScopedPassage {
                    id: position as u32 + 1,
                    document: document as u32 + 1,
                    text: &passage.text,
                }
            })
            .collect()
    }

    /// Produce a draft only when explicitly requested. The caller chooses what
    /// to apply or store, independently of this operation.
    pub fn suggest_metadata(
        &self,
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        generator: Option<&mut dyn LocalGenerator>,
        cancel: &Cancellation,
    ) -> Result<Generation<Suggestions>, AnswerError> {
        let context = EvidenceContext {
            index,
            store,
            space,
            cancel,
        };
        self.run(
            context,
            GenerationTask::SuggestMetadata,
            generator,
            |output| {
                let draft: SuggestionsDraft = parse(output)?;
                self.suggestions(draft)
                    .map(|suggestions| match suggestions {
                        Some(suggestions) => Validated::Ready(suggestions),
                        None => Validated::Insufficient,
                    })
            },
        )
    }

    fn run<T>(
        &self,
        context: EvidenceContext<'_>,
        task: GenerationTask<'_>,
        generator: Option<&mut dyn LocalGenerator>,
        validate: impl FnOnce(&str) -> Result<Validated<T>, AnswerError>,
    ) -> Result<Generation<T>, AnswerError> {
        check_active(context.cancel)?;
        let Some(generator) = generator else {
            return Ok(Generation::NoModel);
        };
        if self.passages.is_empty() {
            return Ok(Generation::NoEvidence);
        }
        self.verify(&context)?;
        let model_passages: Vec<_> = self
            .passages
            .iter()
            .enumerate()
            .map(|(index, passage)| ModelPassage {
                id: index as u32 + 1,
                text: &passage.text,
            })
            .collect();
        let output = match task {
            GenerationTask::Answer { .. } => {
                let pdf_layout: Vec<_> = self
                    .passages
                    .iter()
                    .map(|passage| {
                        matches!(
                            passage.location.part(),
                            SemanticPart::Pdf { .. } | SemanticPart::PdfColumn { .. }
                        )
                    })
                    .collect();
                generator.generate_with_pdf_layout(
                    task,
                    &model_passages,
                    &pdf_layout,
                    context.cancel,
                )
            }
            GenerationTask::SuggestMetadata => {
                generator.generate(task, &model_passages, context.cancel)
            }
        }
        .map_err(AnswerError::Model)?;
        let validated = validate(&output)?;
        self.verify(&context)?;
        Ok(match validated {
            Validated::Ready(result) => Generation::Ready(result),
            Validated::Insufficient => Generation::InsufficientEvidence,
            Validated::Conflicting(claims) => Generation::ConflictingEvidence(claims),
        })
    }

    fn verify(&self, context: &EvidenceContext<'_>) -> Result<(), AnswerError> {
        for passage in &self.passages {
            if context.index.read_located_evidence(
                context.store,
                context.space,
                &passage.location,
                context.cancel,
            )? != passage.text
            {
                return Err(AnswerError::CitationExpired);
            }
        }
        check_active(context.cancel)
    }

    fn cite(&self, id: u32, quote: &str) -> Result<Citation, AnswerError> {
        let index = id.checked_sub(1).ok_or(AnswerError::InvalidAnswer)? as usize;
        let passage = self.passages.get(index).ok_or(AnswerError::InvalidAnswer)?;
        let offset = quote_offset(&passage.text, quote).ok_or(AnswerError::InvalidAnswer)?;
        passage.cite_range(offset)
    }

    fn claims(&self, drafts: Vec<ClaimDraft>) -> Result<Vec<Claim>, AnswerError> {
        if drafts.len() > MAX_CLAIMS {
            return Err(AnswerError::InvalidAnswer);
        }
        let mut claims = Vec::<Claim>::new();
        for draft in drafts {
            if !(1..=MAX_CITATIONS).contains(&draft.sources.len())
                || claims.iter().any(|claim| claim.text() == draft.quote)
            {
                return Err(AnswerError::InvalidAnswer);
            }
            let mut citations = Vec::new();
            for id in draft.sources {
                let citation = self.cite(id, &draft.quote)?;
                if citations.iter().any(|prior| prior == &citation) {
                    return Err(AnswerError::InvalidAnswer);
                }
                citations.push(citation);
            }
            if let Some(focus) = &draft.focus
                && draft
                    .quote
                    .get(focus.clone())
                    .is_none_or(|text| text.trim().is_empty() || text == draft.quote)
            {
                return Err(AnswerError::InvalidAnswer);
            }
            claims.push(Claim {
                citations,
                focus: draft.focus,
                table_field: None,
                table_calculation: None,
                table_selection: None,
                measurement_comparison: None,
                table_inventory: None,
            });
        }
        Ok(claims)
    }

    fn suggestions(&self, draft: SuggestionsDraft) -> Result<Option<Suggestions>, AnswerError> {
        if draft.tags.len() > MAX_TAGS {
            return Err(AnswerError::InvalidAnswer);
        }
        let summary = self.claims(draft.summary)?;
        let mut tags = Vec::<SuggestedTag>::new();
        for tag in draft.tags {
            let folded = tag.tag.to_lowercase();
            if tag.tag.is_empty()
                || tag.tag.len() > MAX_TAG_BYTES
                || !tag
                    .tag
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                || !tag.tag.chars().any(char::is_alphanumeric)
                || !tag.quote.to_lowercase().contains(&folded)
                || tags.iter().any(|prior| prior.tag.to_lowercase() == folded)
            {
                return Err(AnswerError::InvalidAnswer);
            }
            tags.push(SuggestedTag {
                tag: tag.tag,
                citation: self.cite(tag.source, &tag.quote)?,
            });
        }
        Ok((!summary.is_empty() || !tags.is_empty()).then_some(Suggestions { summary, tags }))
    }
}

fn validate_question(question: &str) -> Result<(), AnswerError> {
    if question.trim().is_empty() || question.len() > MAX_QUESTION_BYTES {
        return Err(AnswerError::InvalidQuestion);
    }
    Ok(())
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// The shared byte witness used before review and when materializing a citation.
/// Overlapping occurrences remain ambiguous and are rejected as well.
fn quote_offset(text: &str, quote: &str) -> Option<Range<usize>> {
    if quote.trim().is_empty() || quote.len() > MAX_QUOTE_BYTES {
        return None;
    }
    let start = text.find(quote)?;
    let next = text.ceil_char_boundary(start + 1);
    (!text[next..].contains(quote)).then_some(start..start + quote.len())
}

fn check_active(cancel: &Cancellation) -> Result<(), AnswerError> {
    cancel.check().map_err(|_| TextIndexError::Cancelled.into())
}

fn parse<T: serde::de::DeserializeOwned>(output: &str) -> Result<T, AnswerError> {
    if output.len() > MAX_RESPONSE_BYTES {
        return Err(AnswerError::InvalidAnswer);
    }
    serde_json::from_str(output).map_err(|_| AnswerError::InvalidAnswer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimDraft {
    quote: String,
    sources: Vec<u32>,
    #[serde(default)]
    focus: Option<Range<usize>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerDraft {
    /// Third-party generators that emit only `claims` retain their prior
    /// extractive contract. The pinned Ollama provider always supplies this.
    #[serde(default)]
    assessment: Option<AnswerAssessment>,
    claims: Vec<ClaimDraft>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AnswerAssessment {
    Supported,
    Insufficient,
    Conflicting,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TagDraft {
    tag: String,
    source: u32,
    quote: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuggestionsDraft {
    summary: Vec<ClaimDraft>,
    tags: Vec<TagDraft>,
}

/// Built-in research task presets for the docked AI workbench.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResearchPreset {
    Summary,
    Compare,
    ExtractTable,
    StudyGuide,
    Critique,
}

impl ResearchPreset {
    pub const ALL: [Self; 5] = [
        Self::Summary,
        Self::Compare,
        Self::ExtractTable,
        Self::StudyGuide,
        Self::Critique,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Summary => "总结简报",
            Self::Compare => "对比要点",
            Self::ExtractTable => "提取表格",
            Self::StudyGuide => "学习指南",
            Self::Critique => "缺口审阅",
        }
    }

    pub fn default_question(self) -> &'static str {
        match self {
            Self::Summary => "请基于当前资料生成一份结构化研究简报，提炼核心结论与关键数据。",
            Self::Compare => "请对比这些资料中的核心观点、方法差异和指标变化。",
            Self::ExtractTable => {
                "请将资料中的关键实体、参数、指标或结论提取为清晰的 Markdown 表格。"
            }
            Self::StudyGuide => "请基于这些资料整理一份学习指南：核心概念、关键步骤与自测思考题。",
            Self::Critique => "请审阅这些资料中的假设前提、局限性、未解问题或潜在矛盾。",
        }
    }

    pub fn instruction(self) -> &'static str {
        match self {
            Self::Summary => {
                "Produce a concise structured briefing with headings and bullet points. Cite every factual claim with [n]."
            }
            Self::Compare => {
                "Compare methods, findings, pros/cons, and quantitative results across the provided passages. Use a compact Markdown comparison table where appropriate and cite every item with [n]."
            }
            Self::ExtractTable => {
                "Extract the key structured facts, metrics, or attributes from the passages into a clean Markdown table, adding a Source column with [n] markers."
            }
            Self::StudyGuide => {
                "Organize a practical study guide with: (1) Core Concepts, (2) Key Takeaways, and (3) Review Questions grounded strictly in the passages with [n] citations."
            }
            Self::Critique => {
                "Identify explicit limitations, assumptions, open questions, or disagreements supported by the passages, citing each observation with [n]."
            }
        }
    }
}

/// A numbered, source-located evidence passage prepared for grounded synthesis.
#[derive(Clone, Debug)]
pub struct SynthesisPassage {
    pub id: u32,
    pub label: String,
    pub root: std::path::PathBuf,
    pub relative: std::path::PathBuf,
    pub page: Option<u32>,
    pub range: Range<usize>,
    pub text: String,
}

impl SynthesisPassage {
    pub(crate) fn from_prepared(id: u32, passage: &VerifiedPassage) -> Self {
        let loc = passage.location();
        let rel = loc.relative_path().to_path_buf();
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.to_string_lossy().into_owned());
        let page = loc.part().page();
        let label = match page {
            Some(p) => format!("{name} p.{p}"),
            None => name,
        };
        Self {
            id,
            label,
            root: loc.root_path().to_path_buf(),
            relative: rel,
            page,
            range: loc.part().byte_range(),
            text: passage.text().to_owned(),
        }
    }

    pub fn to_citation_record(&self) -> crate::store::AiCitationRecord {
        let snippet: String = self
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect();
        crate::store::AiCitationRecord {
            id: self.id,
            root: self.root.clone(),
            relative: self.relative.clone(),
            page: self.page,
            start: self.range.start,
            end: self.range.end,
            snippet,
        }
    }
}

/// Unified streaming backend supporting loopback Ollama (default) and optional
/// user-configured OpenAI-compatible endpoints.
pub enum SynthesisBackend {
    Ollama(LocalOllamaGenerator),
    OpenAiCompat(OpenAiCompatGenerator),
}

impl SynthesisBackend {
    pub fn stream_synthesis(
        &mut self,
        question: &str,
        history: &[SynthesisTurn],
        passages: &[SynthesisPassage],
        preset: Option<ResearchPreset>,
        cancel: &Cancellation,
        on_token: impl FnMut(&str),
    ) -> Result<SynthesisOutcome, GenerationError> {
        match self {
            Self::Ollama(generator) => generator.stream_grounded_synthesis_passages(
                question, history, passages, preset, cancel, on_token,
            ),
            Self::OpenAiCompat(generator) => generator.stream_grounded_synthesis_passages(
                question, history, passages, preset, cancel, on_token,
            ),
        }
    }
}

/// Reformulate a short follow-up turn using the most recent user turn so hybrid
/// search can retrieve relevant evidence even when the follow-up uses pronouns.
pub fn contextualize_followup_query(question: &str, history: &[SynthesisTurn]) -> String {
    let trimmed = question.trim();
    if history.is_empty() || trimmed.len() >= 96 {
        return trimmed.to_owned();
    }
    let Some(prev_user) = history
        .iter()
        .rev()
        .find(|turn| turn.role == "user" && !turn.content.trim().is_empty())
    else {
        return trimmed.to_owned();
    };
    let prev: String = prev_user
        .content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(96)
        .collect();
    if prev.is_empty() || trimmed.contains(&prev) {
        return trimmed.to_owned();
    }
    let combined = format!("{prev} {trimmed}");
    let mut bounded = String::new();
    for ch in combined.chars() {
        if bounded.len() + ch.len_utf8() > 240 {
            break;
        }
        bounded.push(ch);
    }
    bounded
}

/// Build an expanded synthesis passage set (up to `SYNTHESIS_MAX_SOURCES` /
/// `SYNTHESIS_MAX_SOURCE_BYTES`) from ranked search hits, or directly from
/// authorized local documents when scoping to Current Document / Collection.
pub fn prepare_synthesis_passages(
    index: &SemanticIndex<'_>,
    store: &Store,
    space: SpaceId,
    query: &str,
    hits: &[TextHit],
    evidence: &[SemanticEvidence],
    cancel: &Cancellation,
) -> Result<Vec<SynthesisPassage>, AnswerError> {
    let mut passages = Vec::new();
    let mut used_bytes = 0usize;
    let terms = crate::text_index::answer_query(query, MAX_QUESTION_BYTES)
        .map(|(q, t)| (q.into_owned(), t))
        .unwrap_or_else(|_| (query.trim().to_owned(), Vec::new()));
    let mut seen_locs = HashSet::new();

    for hit in hits.iter().take(MAX_CANDIDATES) {
        check_active(cancel)?;
        if passages.len() >= SYNTHESIS_MAX_SOURCES || used_bytes >= SYNTHESIS_MAX_SOURCE_BYTES {
            break;
        }
        let sem = evidence.iter().find(|ev| {
            ev.hit().root() == hit.root() && ev.hit().relative_path() == hit.relative_path()
        });
        let Some(AnswerPassages {
            primary,
            supplements,
            reserve,
            ..
        }) = index.answer_passages(store, space, hit, (&terms.0, &terms.1), sem, cancel)?
        else {
            continue;
        };
        for cand in std::iter::once(primary)
            .chain(supplements.into_iter().take(2))
            .chain(reserve.into_iter().take(1))
        {
            if passages.len() >= SYNTHESIS_MAX_SOURCES {
                break;
            }
            if used_bytes + cand.text.len() > SYNTHESIS_MAX_SOURCE_BYTES {
                continue;
            }
            let loc = &cand.location;
            let key = (
                loc.root_path().to_path_buf(),
                loc.relative_path().to_path_buf(),
                loc.part().page(),
                loc.part().byte_range().start,
            );
            if !seen_locs.insert(key) {
                continue;
            }
            used_bytes += cand.text.len();
            let id = passages.len() as u32 + 1;
            let rel = loc.relative_path().to_path_buf();
            let name = rel
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel.to_string_lossy().into_owned());
            let page = loc.part().page();
            let label = match page {
                Some(p) => format!("{name} p.{p}"),
                None => name,
            };
            passages.push(SynthesisPassage {
                id,
                label,
                root: loc.root_path().to_path_buf(),
                relative: rel,
                page,
                range: loc.part().byte_range(),
                text: cand.text,
            });
        }
    }
    Ok(passages)
}

/// Extract synthesis passages directly from explicit authorized document paths
/// (e.g., Current Document or Collection scope) without needing a prior search.
pub fn prepare_document_synthesis_passages(
    store: &Store,
    space: SpaceId,
    doc_paths: &[std::path::PathBuf],
    query: &str,
    cancel: &Cancellation,
) -> Result<Vec<SynthesisPassage>, AnswerError> {
    let roots = store.roots(space).map_err(TextIndexError::Store)?;
    let query_terms: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && !('\u{3400}'..='\u{9fff}').contains(&ch))
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_lowercase)
        .take(16)
        .collect();

    let mut passages = Vec::new();
    let mut used_bytes = 0usize;
    let per_doc_cap = if doc_paths.len() <= 1 {
        SYNTHESIS_MAX_SOURCES
    } else if doc_paths.len() <= 4 {
        4
    } else {
        2
    };

    for path in doc_paths.iter().take(SYNTHESIS_MAX_SOURCES) {
        check_active(cancel)?;
        if passages.len() >= SYNTHESIS_MAX_SOURCES || used_bytes >= SYNTHESIS_MAX_SOURCE_BYTES {
            break;
        }
        let Some(root) = roots
            .iter()
            .filter(|r| path.starts_with(&r.path))
            .max_by_key(|r| r.path.as_os_str().len())
        else {
            continue;
        };
        let Ok(relative) = path.strip_prefix(&root.path) else {
            continue;
        };
        let name = relative
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| relative.to_string_lossy().into_owned());

        // Handle PDFs via jwm_pdf batched extraction (up to 32 pages)
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        {
            let Ok(file) = std::fs::File::open(path) else {
                continue;
            };
            let is_cancelled = || cancel.check().is_err();
            let Ok(pdf) = jwm_pdf::PdfDocument::open(file, &is_cancelled) else {
                continue;
            };
            let max_pages = pdf.page_count().min(32);
            let mut scored_pages = Vec::new();
            let mut batch_start = 1u32;
            while batch_start <= max_pages {
                check_active(cancel)?;
                let batch_end = (batch_start + jwm_pdf::MAX_EXTRACT_PAGE_BATCH - 1).min(max_pages);
                if let Ok(pages) = pdf.extract_pages(batch_start, batch_end, &is_cancelled) {
                    for page in pages {
                        let trimmed = page.text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let score = score_text_against_terms(trimmed, &query_terms);
                        scored_pages.push((score, page.page, trimmed.to_owned()));
                    }
                }
                batch_start = batch_end + 1;
            }
            if !query_terms.is_empty() {
                scored_pages.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            }
            for (_, page_no, text) in scored_pages.into_iter().take(per_doc_cap) {
                if passages.len() >= SYNTHESIS_MAX_SOURCES {
                    break;
                }
                let end = text.floor_char_boundary(text.len().min(SYNTHESIS_CHUNK_BYTES));
                let slice = text[..end].to_owned();
                if used_bytes + slice.len() > SYNTHESIS_MAX_SOURCE_BYTES {
                    continue;
                }
                used_bytes += slice.len();
                passages.push(SynthesisPassage {
                    id: passages.len() as u32 + 1,
                    label: format!("{name} p.{page_no}"),
                    root: root.path.clone(),
                    relative: relative.to_path_buf(),
                    page: Some(page_no),
                    range: 0..end,
                    text: slice,
                });
            }
            continue;
        }

        // Plain text / Markdown / source code
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let mut chunks = slice_text_chunks(&text, SYNTHESIS_CHUNK_BYTES);
        if !query_terms.is_empty() {
            chunks.sort_by(|a, b| {
                let sa = score_text_against_terms(&text[a.clone()], &query_terms);
                let sb = score_text_against_terms(&text[b.clone()], &query_terms);
                sb.cmp(&sa).then_with(|| a.start.cmp(&b.start))
            });
        }
        let mut picked: Vec<Range<usize>> = chunks.into_iter().take(per_doc_cap).collect();
        picked.sort_by_key(|r| r.start);
        for range in picked {
            if passages.len() >= SYNTHESIS_MAX_SOURCES {
                break;
            }
            let slice = text[range.clone()].trim().to_owned();
            if slice.is_empty() || used_bytes + slice.len() > SYNTHESIS_MAX_SOURCE_BYTES {
                continue;
            }
            used_bytes += slice.len();
            passages.push(SynthesisPassage {
                id: passages.len() as u32 + 1,
                label: name.clone(),
                root: root.path.clone(),
                relative: relative.to_path_buf(),
                page: None,
                range,
                text: slice,
            });
        }
    }
    Ok(passages)
}

fn score_text_against_terms(text: &str, terms: &[String]) -> usize {
    if terms.is_empty() {
        return 0;
    }
    let lower = text.to_lowercase();
    terms.iter().filter(|t| lower.contains(t.as_str())).count()
}

fn slice_text_chunks(text: &str, max_bytes: usize) -> Vec<Range<usize>> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < text.len() && chunks.len() < 32 {
        let hard_end = text.floor_char_boundary((start + max_bytes).min(text.len()));
        let end = if hard_end == text.len() {
            hard_end
        } else {
            text[start..hard_end]
                .rfind("\n\n")
                .filter(|pos| *pos > max_bytes / 2)
                .map(|pos| start + pos)
                .or_else(|| {
                    text[start..hard_end]
                        .rfind('\n')
                        .filter(|pos| *pos > max_bytes / 2)
                        .map(|pos| start + pos)
                })
                .unwrap_or(hard_end)
        };
        if end <= start {
            break;
        }
        chunks.push(start..end);
        start = end;
        while start < text.len() && matches!(text.as_bytes()[start], b'\n' | b'\r' | b' ') {
            start += 1;
        }
    }
    chunks
}

#[cfg(test)]
mod tests;
