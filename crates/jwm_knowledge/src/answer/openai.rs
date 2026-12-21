//! Optional OpenAI-compatible chat completions adapter (local llama.cpp / vLLM /
//! LM Studio / Ollama `/v1` or user-configured compatible endpoints).

use std::{
    io::{BufRead, BufReader},
    time::Duration,
};

use jwm_file_core::Cancellation;
use serde::Deserialize;
use serde_json::json;

use super::{
    GenerationError, MAX_RESPONSE_BYTES, ResearchPreset, SynthesisOutcome, SynthesisPassage,
    SynthesisTurn,
    ollama::{SYNTHESIS_SYSTEM, build_synthesis_prompt, parse_citation_markers},
    validate_question,
};

/// Streaming grounded synthesis client for any OpenAI-compatible `/v1/chat/completions`
/// server (local or explicitly opted-in remote endpoint).
pub struct OpenAiCompatGenerator {
    agent: ureq::Agent,
    base_url: String,
    model: String,
    api_key: Option<String>,
}

impl OpenAiCompatGenerator {
    /// Construct a client targeting `base_url` (e.g. `http://127.0.0.1:8080/v1`
    /// or `https://api.example.com/v1`). Only `http://` and `https://` URLs are accepted.
    pub fn new(base_url: &str, model: &str, api_key: Option<&str>) -> Option<Self> {
        let normalized = normalize_base_url(base_url)?;
        let model = model.trim();
        if model.is_empty() || model.len() > 160 || model.chars().any(char::is_control) {
            return None;
        }
        let key = api_key
            .map(str::trim)
            .filter(|k| !k.is_empty() && k.len() <= 512 && !k.chars().any(char::is_control))
            .map(str::to_owned);
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        Some(Self {
            agent: config.into(),
            base_url: normalized,
            model: model.to_owned(),
            api_key: key,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Stream grounded synthesis over `passages` via SSE `POST {base_url}/chat/completions`.
    pub fn stream_grounded_synthesis_passages(
        &mut self,
        question: &str,
        history: &[SynthesisTurn],
        passages: &[SynthesisPassage],
        preset: Option<ResearchPreset>,
        cancel: &Cancellation,
        mut on_token: impl FnMut(&str),
    ) -> Result<SynthesisOutcome, GenerationError> {
        validate_question(question).map_err(|_| GenerationError::InvalidOutput)?;
        let max_id = passages.len() as u32;
        if max_id == 0 {
            return Err(GenerationError::Unavailable(
                "No verified passages available",
            ));
        }

        let user_prompt = build_synthesis_prompt(question, history, passages, preset);
        let payload = json!({
            "model": self.model,
            "stream": true,
            "temperature": 0.15,
            "max_tokens": 2048,
            "messages": [
                {"role": "system", "content": SYNTHESIS_SYSTEM},
                {"role": "user", "content": user_prompt}
            ]
        });
        let body = serde_json::to_vec(&payload).map_err(|_| GenerationError::InvalidOutput)?;
        cancel.check().map_err(|_| GenerationError::Cancelled)?;

        let endpoint = format!("{}/chat/completions", self.base_url);
        let mut req = self
            .agent
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream");
        if let Some(key) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response = req.send(&body).map_err(|_| {
            GenerationError::Unavailable("OpenAI-compatible endpoint did not complete request")
        })?;
        if response.status() != 200 {
            return Err(GenerationError::Unavailable(
                "OpenAI-compatible endpoint refused the chat request",
            ));
        }

        let mut reader = BufReader::new(response.body_mut().as_reader());
        let mut line = String::new();
        let mut full_text = String::new();
        while {
            line.clear();
            reader
                .read_line(&mut line)
                .map_err(|_| GenerationError::InvalidOutput)?
                > 0
        } {
            cancel.check().map_err(|_| GenerationError::Cancelled)?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            let Some(data) = trimmed.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data == "[DONE]" {
                break;
            }
            if let Some(delta) = parse_sse_delta(data)
                && !delta.is_empty()
            {
                if full_text.len() + delta.len() > MAX_RESPONSE_BYTES {
                    break;
                }
                full_text.push_str(&delta);
                on_token(&delta);
            }
        }
        if full_text.is_empty() {
            return Err(GenerationError::InvalidOutput);
        }
        let (cited_sources, unverified_citations) = parse_citation_markers(&full_text, max_id);
        Ok(SynthesisOutcome {
            text: full_text,
            cited_sources,
            unverified_citations,
        })
    }
}

/// Discover model IDs from an OpenAI-compatible `GET {base_url}/models` endpoint.
pub fn discover_openai_models(
    base_url: &str,
    api_key: Option<&str>,
    cancel: &Cancellation,
) -> Result<Vec<String>, GenerationError> {
    let normalized =
        normalize_base_url(base_url).ok_or(GenerationError::Unavailable("Invalid endpoint URL"))?;
    cancel.check().map_err(|_| GenerationError::Cancelled)?;
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(Duration::from_secs(8)))
        .build();
    let agent: ureq::Agent = config.into();
    let mut req = agent.get(format!("{normalized}/models"));
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req
        .call()
        .map_err(|_| GenerationError::Unavailable("OpenAI-compatible endpoint did not respond"))?;
    if resp.status() != 200 {
        return Err(GenerationError::Unavailable(
            "OpenAI-compatible endpoint refused /models",
        ));
    }
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_vec()
        .map_err(|_| GenerationError::InvalidOutput)?;

    #[derive(Deserialize)]
    struct ModelsEnvelope {
        data: Vec<ModelItem>,
    }
    #[derive(Deserialize)]
    struct ModelItem {
        id: String,
    }
    let env: ModelsEnvelope =
        serde_json::from_slice(&bytes).map_err(|_| GenerationError::InvalidOutput)?;
    let mut ids: Vec<String> = env
        .data
        .into_iter()
        .map(|item| item.id)
        .filter(|id| !id.is_empty() && id.len() <= 160)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

pub fn normalize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return None;
    }
    let valid_scheme = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    if !valid_scheme {
        return None;
    }
    if trimmed.ends_with("/chat/completions") {
        return Some(trimmed.trim_end_matches("/chat/completions").to_owned());
    }
    Some(trimmed.to_owned())
}

fn parse_sse_delta(json_chunk: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Chunk {
        #[serde(default)]
        choices: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        #[serde(default)]
        delta: Delta,
    }
    #[derive(Default, Deserialize)]
    struct Delta {
        #[serde(default)]
        content: Option<String>,
    }
    let parsed: Chunk = serde_json::from_str(json_chunk).ok()?;
    parsed.choices.into_iter().next()?.delta.content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls_and_parses_sse_deltas() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/v1/"),
            Some("http://127.0.0.1:8080/v1".into())
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:11434/v1/chat/completions"),
            Some("http://127.0.0.1:11434/v1".into())
        );
        assert!(normalize_base_url("ftp://example.com/v1").is_none());
        assert!(normalize_base_url("file:///etc/passwd").is_none());

        let chunk = r#"{"choices":[{"delta":{"content":"Hello [1]"}}]}"#;
        assert_eq!(parse_sse_delta(chunk), Some("Hello [1]".into()));
        let empty = r#"{"choices":[{"delta":{}}]}"#;
        assert_eq!(parse_sse_delta(empty), None);
    }
}
