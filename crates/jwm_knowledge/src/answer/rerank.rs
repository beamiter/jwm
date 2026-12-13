//! Optional, loopback-only passage reranking with native citation locators.

use super::{
    AnswerError, EvidenceContext, MAX_QUESTION_BYTES, MAX_SOURCE_BYTES, MAX_SOURCES,
    PreparedSources, VerifiedPassage, check_active, validate_question,
};
use crate::{
    semantic_index::{RerankCandidate, SemanticIndex, SemanticPart, plain_ranges_overlap},
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndexError},
};
use jwm_file_core::Cancellation;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

const PROTOCOL: &str = "jwm-evidence-reranker-v1";
const MODEL_SHA256: &str = "e9d8ebf845c413e981c175bfe49a3bfa9b3dcce2a3ba54875ee5df5a58639fbe";
const TOKENIZER_SHA256: &str = "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66";
const MAX_CANDIDATES: usize = 94;
const MAX_PASSAGE_BYTES: usize = 1360;
const DOCUMENT_SCORE_GAP: f64 = 1.0;

pub struct LocalReranker {
    agent: ureq::Agent,
    origin: String,
}

#[derive(Deserialize)]
struct Identity {
    protocol: String,
    model_sha256: String,
    tokenizer_sha256: String,
}

impl Identity {
    fn matches(&self) -> bool {
        self.protocol == PROTOCOL
            && self.model_sha256 == MODEL_SHA256
            && self.tokenizer_sha256 == TOKENIZER_SHA256
    }
}

impl LocalReranker {
    pub fn new(port: u16) -> Option<Self> {
        if port == 0 {
            return None;
        }
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_millis(500)))
            .timeout_global(Some(Duration::from_secs(4)))
            .build()
            .into();
        Some(Self {
            agent,
            origin: format!("http://127.0.0.1:{port}"),
        })
    }

    pub fn from_environment() -> Option<Self> {
        Self::new(std::env::var("JWM_ANSWER_RERANK_PORT").ok()?.parse().ok()?)
    }

    fn scores(
        &self,
        question: &str,
        passages: &[RerankCandidate],
        cancel: &Cancellation,
    ) -> Option<Vec<f64>> {
        if question.len() > MAX_QUESTION_BYTES
            || !(1..=MAX_CANDIDATES).contains(&passages.len())
            || passages.iter().any(|candidate| {
                candidate.text.is_empty() || candidate.text.len() > MAX_PASSAGE_BYTES
            })
        {
            return None;
        }
        cancel.check().ok()?;
        let mut status = self
            .agent
            .get(format!("{}/status", self.origin))
            .call()
            .ok()?;
        if status.status() != 200 {
            return None;
        }
        let status: Identity = serde_json::from_slice(
            &status
                .body_mut()
                .with_config()
                .limit(2048)
                .read_to_vec()
                .ok()?,
        )
        .ok()?;
        if !status.matches() {
            return None;
        }
        cancel.check().ok()?;
        let texts: Vec<_> = passages
            .iter()
            .map(|passage| passage.text.as_str())
            .collect();
        let request = serde_json::to_vec(&json!({"question": question, "passages": texts})).ok()?;
        let mut response = self
            .agent
            .post(format!("{}/score", self.origin))
            .header("Content-Type", "application/json")
            .send(request.as_slice())
            .ok()?;
        cancel.check().ok()?;
        if response.status() != 200 {
            return None;
        }
        #[derive(Deserialize)]
        struct Scores {
            #[serde(flatten)]
            identity: Identity,
            scores: Vec<f64>,
        }
        let reply: Scores = serde_json::from_slice(
            &response
                .body_mut()
                .with_config()
                .limit(8192)
                .read_to_vec()
                .ok()?,
        )
        .ok()?;
        (reply.identity.matches()
            && reply.scores.len() == texts.len()
            && reply.scores.iter().all(|score| score.is_finite()))
        .then_some(reply.scores)
    }
}

impl PreparedSources {
    /// Rerank ordinary PDF evidence within the existing search scope when the
    /// local ranker and source ranking agree on the same document.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the public search scope, ranking inputs and cancellation explicit"
    )]
    pub fn rerank_pdf_evidence(
        self,
        index: &SemanticIndex<'_>,
        store: &Store,
        space: SpaceId,
        question: &str,
        hits: &[TextHit],
        ranker: &LocalReranker,
        cancel: &Cancellation,
    ) -> Result<Self, AnswerError> {
        validate_question(question)?;
        check_active(cancel)?;
        let Some(anchor) = self.passages.first() else {
            return Ok(self);
        };
        if self
            .display_passages()
            .any(|passage| !matches!(passage.location().part(), SemanticPart::Pdf { .. }))
            || question
                .split(|ch: char| !ch.is_alphanumeric())
                .any(|word| {
                    [
                        "compare",
                        "comparison",
                        "across",
                        "versus",
                        "between",
                        "both",
                        "contrast",
                    ]
                    .iter()
                    .any(|cue| word.eq_ignore_ascii_case(cue))
                })
        {
            return Ok(self);
        }

        let (authorization, _) = store
            .root_authorization(space)
            .map_err(TextIndexError::from)?;
        let (query, terms) = crate::text_index::answer_query(question, MAX_QUESTION_BYTES)?;
        let mut candidates = match index.pdf_rerank_candidates(store, space, &query, hits, cancel) {
            Ok(candidates) if !candidates.is_empty() => candidates,
            Err(TextIndexError::Cancelled) => return Err(TextIndexError::Cancelled.into()),
            _ => return Ok(self),
        };
        for passage in self.display_passages() {
            let location = passage.location();
            if candidates
                .iter()
                .any(|candidate| candidate.location == *location)
            {
                continue;
            }
            if let Some(candidate) = candidates
                .iter()
                .find(|candidate| same_document(&candidate.location, location))
            {
                candidates.push(RerankCandidate {
                    document: candidate.document,
                    location: location.clone(),
                    text: passage.text().to_owned(),
                });
            }
        }
        if !candidates.iter().any(|candidate| {
            candidate.document == 0 && same_document(&candidate.location, anchor.location())
        }) {
            return Ok(self);
        }
        let scores = ranker.scores(&query, &candidates, cancel);
        check_active(cancel)?;
        if store
            .root_authorization(space)
            .map_err(TextIndexError::from)?
            .0
            != authorization
        {
            return Err(TextIndexError::RootNotAuthorized.into());
        }
        let Some(scores) = scores else {
            return Ok(self);
        };
        let Some(mut passages) = pack_anchored(candidates, scores) else {
            return Ok(self);
        };
        let views: Vec<_> = passages
            .iter()
            .map(|passage| (&passage.location, passage.text.as_str()))
            .collect();
        if let Some((position, location, text)) =
            index.prefer_pdf_column(store, space, &query, &terms, &views, cancel)?
        {
            passages[position] = VerifiedPassage { location, text };
        }
        let prepared = Self {
            passages,
            supplement: None,
            order_witness: None,
            comparison: Vec::new(),
            training: Vec::new(),
            fact: None,
            fact_scope_unresolved: false,
        };
        prepared.verify(&EvidenceContext {
            index,
            store,
            space,
            cancel,
        })?;
        Ok(prepared)
    }
}

pub(super) fn same_document(
    a: &crate::semantic_index::EvidenceLocator,
    b: &crate::semantic_index::EvidenceLocator,
) -> bool {
    a.root_path() == b.root_path()
        && a.relative_path() == b.relative_path()
        && a.version_key() == b.version_key()
}

fn pack_anchored(
    candidates: Vec<RerankCandidate>,
    scores: Vec<f64>,
) -> Option<Vec<VerifiedPassage>> {
    let mut ranked: Vec<_> = candidates.into_iter().zip(scores).collect();
    ranked.sort_by(|(_, left), (_, right)| right.total_cmp(left));
    let (best, score) = ranked.first()?;
    if best.document != 0
        || ranked.iter().any(|(candidate, other_score)| {
            candidate.document != best.document && score - other_score < DOCUMENT_SCORE_GAP
        })
    {
        return None;
    }
    let mut remaining = MAX_SOURCE_BYTES;
    let mut passages: Vec<VerifiedPassage> = Vec::new();
    for (candidate, _) in ranked {
        if candidate.document != 0
            || candidate.text.len() > remaining
            || passages.iter().any(|passage| {
                plain_ranges_overlap(passage.location.part(), candidate.location.part())
            })
        {
            continue;
        }
        remaining -= candidate.text.len();
        passages.push(VerifiedPassage {
            location: candidate.location,
            text: candidate.text,
        });
        if passages.len() == MAX_SOURCES {
            break;
        }
    }
    (!passages.is_empty()).then_some(passages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    fn candidate(document: usize, start: usize) -> RerankCandidate {
        let location = serde_json::from_value(json!({
            "version": 1, "space": vec![1; 8], "authorization": 1,
            "root_path": [47], "root_identity": [1],
            "relative": [b'a' + document as u8],
            "revision": vec![1; 56],
            "part": {"pdf": {"page": 1, "byte_range": {"start": start, "end": start + 4}}}
        }))
        .unwrap();
        RerankCandidate {
            document,
            location,
            text: "Text".into(),
        }
    }

    #[test]
    fn ranking_requires_agreement_on_the_anchored_document() {
        assert!(pack_anchored(vec![candidate(0, 0), candidate(1, 0)], vec![0.5, 3.0]).is_none());
        assert!(pack_anchored(vec![candidate(0, 0), candidate(1, 0)], vec![3.0, 2.5]).is_none());
        let selected = pack_anchored(
            vec![
                candidate(0, 0),
                candidate(1, 0),
                candidate(0, 2),
                candidate(0, 4),
            ],
            vec![3.0, 1.0, 2.5, 2.0],
        )
        .unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].location.part().byte_range(), 0..4);
        assert_eq!(selected[1].location.part().byte_range(), 4..8);
    }

    #[test]
    fn unrecognized_service_receives_no_question_or_evidence() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            let body = r#"{"protocol":"other-service","model_sha256":"","tokenizer_sha256":""}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        let ranker = LocalReranker::new(port).unwrap();
        assert!(
            ranker
                .scores(
                    "Private question",
                    &[candidate(0, 0)],
                    &Cancellation::default()
                )
                .is_none()
        );
        assert_eq!(server.join().unwrap(), "GET /status HTTP/1.1\r\n");
    }
}
