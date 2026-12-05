use super::{EmbeddingError, EmbeddingInput, EmbeddingModel, EmbeddingProvider};
use jwm_file_core::Cancellation;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, time::Duration};

pub const OLLAMA_MODEL: &str = "qwen3-embedding:0.6b";
pub const OLLAMA_MODEL_DIGEST: &str =
    "ac6da0dfba84a81fdbfbaf330198c33cd77c4cdfc53e8bc50eb581914a15621d";
const DIMENSIONS: usize = 256;
const INSTRUCTION: &str =
    "Given a research query, retrieve relevant passages that answer the query";

/// Explicit opt-in to a locally installed, digest-pinned Qwen3 embedding model.
/// The loopback server must report that Ollama cloud processing is disabled.
pub struct LocalOllama {
    agent: ureq::Agent,
    origin: String,
}

impl Default for LocalOllama {
    fn default() -> Self {
        Self::new(11434)
    }
}

impl LocalOllama {
    pub fn new(port: u16) -> Self {
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Self {
            agent: config.into(),
            origin: format!("http://127.0.0.1:{port}"),
        }
    }

    fn verify_local_model(&self, cancel: &Cancellation) -> Result<(), EmbeddingError> {
        #[derive(Deserialize)]
        struct Status {
            cloud: Cloud,
        }
        #[derive(Deserialize)]
        struct Cloud {
            disabled: bool,
        }
        #[derive(Deserialize)]
        struct Tags {
            models: Vec<Tag>,
        }
        #[derive(Deserialize)]
        struct Tag {
            model: String,
            digest: String,
        }
        let status: Status = self.json("/api/status", None, cancel)?;
        if !status.cloud.disabled {
            return Err(EmbeddingError::Unavailable("Ollama cloud must be disabled"));
        }
        let tags: Tags = self.json("/api/tags", None, cancel)?;
        if !tags
            .models
            .iter()
            .any(|tag| tag.model == OLLAMA_MODEL && tag.digest == OLLAMA_MODEL_DIGEST)
        {
            return Err(EmbeddingError::Unavailable(
                "The expected local embedding model is missing",
            ));
        }
        Ok(())
    }

    fn json<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&[u8]>,
        cancel: &Cancellation,
    ) -> Result<T, EmbeddingError> {
        cancel.check().map_err(|_| EmbeddingError::Cancelled)?;
        let uri = format!("{}{path}", self.origin);
        let response = match body {
            Some(body) => self
                .agent
                .post(uri)
                .header("Content-Type", "application/json")
                .send(body),
            None => self.agent.get(uri).call(),
        };
        cancel.check().map_err(|_| EmbeddingError::Cancelled)?;
        let mut response =
            response.map_err(|_| EmbeddingError::Unavailable("Local Ollama did not respond"))?;
        if response.status() != 200 {
            return Err(EmbeddingError::Unavailable(
                "Local Ollama refused the request",
            ));
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| EmbeddingError::Unavailable("Could not read the local Ollama response"))?;
        cancel.check().map_err(|_| EmbeddingError::Cancelled)?;
        serde_json::from_slice(&bytes).map_err(|_| EmbeddingError::InvalidOutput)
    }
}

impl EmbeddingProvider for LocalOllama {
    fn model(&self) -> EmbeddingModel {
        EmbeddingModel::new(
            OLLAMA_MODEL,
            format!("ollama:{OLLAMA_MODEL_DIGEST}:qwen3-research-v1"),
            DIMENSIONS,
        )
        .expect("fixed embedding model metadata is valid")
    }

    fn verify(&mut self, cancel: &Cancellation) -> Result<(), EmbeddingError> {
        self.verify_local_model(cancel)
    }

    fn embed(
        &mut self,
        kind: EmbeddingInput,
        inputs: &[&str],
        cancel: &Cancellation,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        #[derive(Serialize)]
        struct Request<'a> {
            model: &'static str,
            input: Vec<std::borrow::Cow<'a, str>>,
            truncate: bool,
            dimensions: usize,
            options: Options,
        }
        #[derive(Serialize)]
        struct Options {
            num_ctx: usize,
        }
        #[derive(Deserialize)]
        struct Response {
            model: String,
            embeddings: Vec<Vec<f32>>,
        }
        if inputs.is_empty()
            || inputs.len() > super::EMBEDDING_BATCH
            || inputs.iter().any(|text| text.len() > super::CHUNK_BYTES)
        {
            return Err(EmbeddingError::Input(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Embedding input exceeds the batch budget",
            )));
        }
        self.verify_local_model(cancel)?;
        let input = inputs
            .iter()
            .map(|text| match kind {
                EmbeddingInput::Passage => (*text).into(),
                EmbeddingInput::Query => format!("Instruct: {INSTRUCTION}\nQuery:{text}").into(),
            })
            .collect();
        let body = serde_json::to_vec(&Request {
            model: OLLAMA_MODEL,
            input,
            truncate: false,
            dimensions: DIMENSIONS,
            options: Options { num_ctx: 2048 },
        })
        .map_err(io::Error::other)
        .map_err(EmbeddingError::Input)?;
        let response: Response = self.json("/api/embed", Some(&body), cancel)?;
        if response.model != OLLAMA_MODEL {
            return Err(EmbeddingError::InvalidOutput);
        }
        self.verify_local_model(cancel)?;
        Ok(response.embeddings)
    }
}
