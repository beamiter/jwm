//! Opt-in extractive answers and draft metadata backed by verified sources.

mod ollama;

use std::{fmt, ops::Range};

use jwm_file_core::Cancellation;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    semantic_index::{EvidenceLocator, HybridSearch, SemanticEvidence, SemanticIndex},
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndexError},
};

pub use ollama::LocalOllamaGenerator;

const MAX_SOURCES: usize = 6;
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
}

#[derive(Debug, Eq, PartialEq)]
pub enum Generation<T> {
    NoModel,
    NoEvidence,
    InsufficientEvidence,
    Ready(T),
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

    /// Byte range in the exact text file or canonical text of the physical PDF page.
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
}

impl Claim {
    /// Claims are exact quotes. The model selects evidence and cannot introduce
    /// paraphrased facts that this core would be unable to support.
    pub fn text(&self) -> &str {
        self.citations[0].quote()
    }

    pub fn citations(&self) -> &[Citation] {
        &self.citations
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
}

struct EvidenceContext<'a> {
    index: &'a SemanticIndex<'a>,
    store: &'a Store,
    space: SpaceId,
    cancel: &'a Cancellation,
}

impl PreparedSources {
    pub fn passages(&self) -> &[VerifiedPassage] {
        &self.passages
    }

    /// `query` is used only to choose a passage for lexical-only hits.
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
        let mut passages = Vec::<VerifiedPassage>::new();
        let mut used = 0;
        for hit in hits.iter().take(MAX_CANDIDATES) {
            check_active(cancel)?;
            let semantic = evidence.iter().find(|evidence| {
                evidence.hit().root() == hit.root()
                    && evidence.hit().relative_path() == hit.relative_path()
            });
            let lexical;
            let evidence = if let Some(evidence) = semantic {
                evidence
            } else {
                lexical = index.evidence_for_hit(store, space, hit, query, cancel)?;
                let Some(evidence) = &lexical else { continue };
                evidence
            };
            let (location, text) = index.locate_evidence(store, space, evidence, cancel)?;
            if text.trim().is_empty() || used + text.len() > MAX_SOURCE_BYTES {
                continue;
            }
            if passages.iter().any(|passage| passage.location == location) {
                continue;
            }
            used += text.len();
            passages.push(VerifiedPassage { location, text });
            if passages.len() == MAX_SOURCES {
                break;
            }
        }
        if store
            .root_authorization(space)
            .map_err(TextIndexError::from)?
            .0
            != authorization
        {
            return Err(TextIndexError::RootNotAuthorized.into());
        }
        Ok(Self { passages })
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
        self.run(context, task, generator, |output| {
            let draft: AnswerDraft = parse(output)?;
            self.claims(draft.claims)
                .map(|claims| (!claims.is_empty()).then_some(claims))
        })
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
            },
        )
    }

    fn run<T>(
        &self,
        context: EvidenceContext<'_>,
        task: GenerationTask<'_>,
        generator: Option<&mut dyn LocalGenerator>,
        validate: impl FnOnce(&str) -> Result<Option<T>, AnswerError>,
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
        let output = generator
            .generate(task, &model_passages, context.cancel)
            .map_err(AnswerError::Model)?;
        let validated = validate(&output)?;
        self.verify(&context)?;
        Ok(match validated {
            Some(result) => Generation::Ready(result),
            None => Generation::InsufficientEvidence,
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
        if quote.trim().is_empty() || quote.len() > MAX_QUOTE_BYTES {
            return Err(AnswerError::InvalidAnswer);
        }
        let start = passage.text.find(quote).ok_or(AnswerError::InvalidAnswer)?;
        let next = passage.text.ceil_char_boundary(start + 1);
        if passage.text[next..].contains(quote) {
            return Err(AnswerError::InvalidAnswer);
        }
        Ok(Citation {
            version: 1,
            passage: passage.location.clone(),
            offset: start..start + quote.len(),
            digest: digest(&passage.text),
            quote: quote.to_owned(),
        })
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
            claims.push(Claim { citations });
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerDraft {
    claims: Vec<ClaimDraft>,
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

#[cfg(test)]
mod tests;
