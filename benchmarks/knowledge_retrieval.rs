//! Paired, offline production-library probe driven by knowledge-retrieval.py.
use jwm_file_core::Cancellation;
#[cfg(feature = "semantic")]
use jwm_knowledge::semantic_index::{
    EmbeddingError, EmbeddingInput, EmbeddingModel, EmbeddingProvider, HybridRequest, LocalOllama,
    OLLAMA_MODEL, OLLAMA_MODEL_DIGEST, SemanticIndex, SemanticStatus,
};
use jwm_knowledge::{store::Store, text_index::TextIndex, text_workspace};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, time::Instant};
use studio_core::Library;

#[cfg(feature = "semantic")]
struct CountedProvider {
    provider: LocalOllama,
    passage_requests: usize,
    passage_inputs: usize,
    query_requests: usize,
}

#[cfg(feature = "semantic")]
impl EmbeddingProvider for CountedProvider {
    fn model(&self) -> EmbeddingModel {
        self.provider.model()
    }

    fn verify(&mut self, cancel: &Cancellation) -> Result<(), EmbeddingError> {
        self.provider.verify(cancel)
    }

    fn embed(
        &mut self,
        kind: EmbeddingInput,
        inputs: &[&str],
        cancel: &Cancellation,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let vectors = self.provider.embed(kind, inputs, cancel)?;
        match kind {
            EmbeddingInput::Passage => {
                self.passage_requests += 1;
                self.passage_inputs += inputs.len();
            }
            EmbeddingInput::Query => self.query_requests += 1,
        }
        Ok(vectors)
    }
}

fn main() {
    let fixture = PathBuf::from(env::args_os().nth(1).expect("fixture directory"));
    let input: Value =
        serde_json::from_slice(&fs::read(fixture.join("queries.json")).unwrap()).unwrap();
    let source = fixture.join("corpus").canonicalize().unwrap();
    let mut store = Store::at(&fixture.join("jwm-profile")).unwrap();
    let space = store.create_space("Paired retrieval evaluation").unwrap();
    let sources_file = fixture.join("jwm-sources.json");
    let sources = if sources_file.is_file() {
        let paths: Vec<String> = serde_json::from_slice(&fs::read(sources_file).unwrap()).unwrap();
        paths.into_iter().map(|path| fixture.join(path)).collect()
    } else {
        vec![source.clone()]
    };
    for root in &sources {
        text_workspace::attach_root(&mut store, space, root).unwrap();
    }
    let roots = store.roots(space).unwrap();
    let index = TextIndex::at(&fixture.join("jwm-index")).unwrap();
    let cancel = Cancellation::default();
    let start = Instant::now();
    let mut indexed = 0;
    for root in &roots {
        indexed += index.rebuild(&store, space, root, &cancel).unwrap().indexed;
    }
    let indexing_ms = start.elapsed().as_secs_f64() * 1000.;
    let studio = Library::new(fixture.join("studio-profile"));
    studio.set_roots(&json!({"roots": [source]})).unwrap();
    let mut rows = Vec::new();
    for case in input.as_array().unwrap() {
        let query = case["query"].as_str().unwrap();
        // First calls are post-index/post-profile setup, with warm filesystem
        // caches. They are separate from the seven repeated warm query samples.
        let start = Instant::now();
        index
            .search_page(&store, space, query, None, 5, &cancel)
            .unwrap();
        let jwm_first_query_ms = start.elapsed().as_secs_f64() * 1000.;
        let start = Instant::now();
        studio
            .search_content(&json!({"query": query, "limit": 5}))
            .unwrap();
        let studio_first_query_ms = start.elapsed().as_secs_f64() * 1000.;
        let mut jwm_times = Vec::new();
        let mut studio_times = Vec::new();
        let mut jwm_paths = Vec::new();
        let mut jwm_path_samples = Vec::new();
        let mut studio_path_samples = Vec::new();
        let mut studio_paths = Vec::new();
        let mut truncated = false;
        let mut scanned = 0;
        for round in 0..7 {
            for implementation in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                if implementation == 0 {
                    let result = index
                        .search_page(&store, space, query, None, 5, &cancel)
                        .unwrap();
                    jwm_times.push(start.elapsed().as_secs_f64() * 1000.);
                    jwm_paths = result
                        .search
                        .hits
                        .iter()
                        .map(|h| h.relative_path().to_string_lossy().into_owned())
                        .collect();
                    jwm_path_samples.push(jwm_paths.clone());
                } else {
                    let result = studio
                        .search_content(&json!({"query": query, "limit": 5}))
                        .unwrap();
                    studio_times.push(start.elapsed().as_secs_f64() * 1000.);
                    studio_paths = result["matches"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|h| h["rel"].as_str().unwrap().to_owned())
                        .collect();
                    studio_path_samples.push(studio_paths.clone());
                    truncated = result["truncated"].as_bool().unwrap();
                    scanned = result["scanned"].as_u64().unwrap();
                }
            }
        }
        rows.push(json!({"id": case["id"], "query": query, "relevant": case["relevant"], "category": case["category"],
            "jwm": {"paths": jwm_paths, "path_samples": jwm_path_samples, "latency_ms": jwm_times, "first_query_ms": jwm_first_query_ms},
            "studio": {"paths": studio_paths, "path_samples": studio_path_samples, "latency_ms": studio_times, "first_query_ms": studio_first_query_ms, "truncated": truncated, "scanned": scanned}}));
    }
    let output = json!({"jwm_indexing_ms": indexing_ms, "jwm_indexed": indexed, "jwm_text_body_index_bytes": jwm_knowledge::text_index::TEXT_BODY_INDEX_BYTES, "rows": rows});
    #[cfg(feature = "semantic")]
    let output = {
        let mut output = output;
        if let Some(port) = env::args().nth(2) {
            assert_eq!(roots.len(), 1, "hybrid shard measurement is not enabled");
            let query_calls = env::args().nth(3).map_or(2, |value| {
                value.parse::<usize>().expect("semantic query calls")
            });
            assert!((1..=2).contains(&query_calls));
            let mut provider = CountedProvider {
                provider: LocalOllama::new(port.parse().expect("semantic loopback port")),
                passage_requests: 0,
                passage_inputs: 0,
                query_requests: 0,
            };
            let semantic = SemanticIndex::new(&index);
            let start = Instant::now();
            let coverage = semantic
                .rebuild(&store, space, &roots, &mut provider, &cancel)
                .expect("digest-pinned local semantic index build");
            let semantic_indexing_ms = start.elapsed().as_secs_f64() * 1000.;
            eprintln!(
                "semantic index documents={} embedded={} chunks={} partial={} indexing_ms={semantic_indexing_ms}",
                coverage.documents, coverage.embedded_documents, coverage.chunks, coverage.partial
            );
            let mut semantic_rows = Vec::new();
            let mut literal_quote_fallbacks = Vec::new();
            for (index, case) in input.as_array().unwrap().iter().enumerate() {
                let query = case["query"].as_str().unwrap();
                let mut durations = Vec::new();
                let mut samples = Vec::new();
                let mut verified = Vec::new();
                let mut route = "hybrid";
                for attempt in 0..query_calls {
                    let start = Instant::now();
                    let result = semantic
                        .search(
                            &store,
                            space,
                            HybridRequest {
                                query,
                                roots: &roots,
                                limit: 5,
                                provider: Some(&mut provider),
                            },
                            &cancel,
                        )
                        .expect("production hybrid search");
                    durations.push(start.elapsed().as_secs_f64() * 1000.);
                    route = match result.status {
                        SemanticStatus::Ready(_) => "hybrid",
                        SemanticStatus::FilteredLexical
                            if jwm_knowledge::text_index::search_required_phrases(query)
                                .unwrap()
                                .is_none() =>
                        {
                            assert!(result.evidence.is_empty());
                            "literal_malformed_quote"
                        }
                        status => panic!("unexpected semantic status {status:?} for {query:?}"),
                    };
                    let paths: Vec<_> = result
                        .page
                        .search
                        .hits
                        .iter()
                        .map(|hit| hit.relative_path().to_string_lossy().into_owned())
                        .collect();
                    if route == "literal_malformed_quote" {
                        assert_eq!(json!(paths), output["rows"][index]["jwm"]["paths"]);
                    }
                    samples.push(paths);
                    if attempt + 1 == query_calls {
                        for evidence in &result.evidence {
                            let text = semantic
                                .read_evidence(&store, space, evidence, &cancel)
                                .expect("winning evidence matches the current source");
                            let range = evidence.part().byte_range();
                            verified.push(json!({"path": evidence.hit().relative_path().to_string_lossy(), "physical_page": evidence.part().page(), "byte_start": range.start, "byte_end": range.end, "verified_bytes": text.len()}));
                        }
                    }
                }
                let measured = query_calls - 1;
                if route == "literal_malformed_quote" {
                    literal_quote_fallbacks.push(case["id"].clone());
                }
                eprintln!(
                    "semantic query={} calls={} first_ms={} measured_ms={}",
                    case["id"], query_calls, durations[0], durations[measured]
                );
                semantic_rows.push(json!({"id":case["id"],"query":case["query"],"relevant":case["relevant"],"category":case["category"],"semantic":{"paths":samples[measured],"path_samples":[samples[measured]],"latency_ms":[durations[measured]],"first_query_ms":durations[0],"first_paths":samples[0],"route":route,"verified_evidence":verified}}));
            }
            let measurement = if query_calls == 1 {
                "production SemanticIndex hybrid query, 1 first API submission per original question with no warm repeat, limit 5; first-call latency and verified source evidence retained"
            } else {
                "production SemanticIndex hybrid query, 1 first and 1 warm API submission per original question, limit 5; source evidence verified outside query timing"
            };
            assert_eq!(
                provider.query_requests,
                (semantic_rows.len() - literal_quote_fallbacks.len()) * query_calls
            );
            output["semantic"] = json!({"model": OLLAMA_MODEL, "model_digest": OLLAMA_MODEL_DIGEST, "indexing_ms": semantic_indexing_ms,"coverage":{"documents":coverage.documents,"embedded_documents":coverage.embedded_documents,"chunks":coverage.chunks,"partial":coverage.partial},"model_requests":{"index_batches":provider.passage_requests,"indexed_passage_inputs":provider.passage_inputs,"query_calls":provider.query_requests},"calls_per_question": query_calls, "literal_quote_fallbacks": literal_quote_fallbacks, "measured_sample": if query_calls == 1 {"first"} else {"warm"}, "measurement":measurement, "rows":semantic_rows});
        }
        output
    };
    println!("{output}");
}
