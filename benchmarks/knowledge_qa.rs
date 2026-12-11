//! End-to-end retrieval, bounded source preparation, generation and citation check.

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{
        Claim, Generation, GenerationError, GenerationTask, LocalGenerator, LocalOllamaGenerator,
        ModelPassage, PreparedSources,
    },
    semantic_index::{HybridRequest, LocalOllama, SemanticIndex, SemanticStatus},
    store::Store,
    text_index::{TextHit, TextIndex},
    text_workspace,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    time::Instant,
};
use studio_core::Library;

struct RecordedGenerator {
    inner: LocalOllamaGenerator,
    replies: Vec<Value>,
}

impl RecordedGenerator {
    fn record(
        &mut self,
        passages: &[ModelPassage<'_>],
        result: Result<String, GenerationError>,
    ) -> Result<String, GenerationError> {
        self.replies.push(match &result {
            Ok(output) => json!({"input_passages":passages,"output":output}),
            Err(error) => json!({"input_passages":passages,"error":format!("{error:?}")}),
        });
        result
    }
}

impl LocalGenerator for RecordedGenerator {
    fn generate(
        &mut self,
        task: GenerationTask<'_>,
        passages: &[ModelPassage<'_>],
        cancel: &Cancellation,
    ) -> Result<String, GenerationError> {
        let result = self.inner.generate(task, passages, cancel);
        self.record(passages, result)
    }

    #[cfg(feature = "pdf-layout")]
    fn generate_with_pdf_layout(
        &mut self,
        task: GenerationTask<'_>,
        passages: &[ModelPassage<'_>],
        pdf_layout: &[bool],
        cancel: &Cancellation,
    ) -> Result<String, GenerationError> {
        let result = self
            .inner
            .generate_with_pdf_layout(task, passages, pdf_layout, cancel);
        self.record(passages, result)
    }
}

fn milliseconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn source_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .expect("result must remain inside its evaluated corpus")
        .to_string_lossy()
        .into_owned()
}

fn claims(
    claims: &[Claim],
    semantic: &SemanticIndex<'_>,
    store: &Store,
    space: jwm_knowledge::store::SpaceId,
    cancel: &Cancellation,
    base: &Path,
) -> Value {
    Value::Array(claims.iter().map(|claim| {
        let citations: Vec<_> = claim.citations().iter().map(|citation| {
            let check = citation.read(semantic, store, space, cancel);
            json!({"path":source_path(base,&citation.location().root_path().join(citation.location().relative_path())),"part":citation.location().part(),"quote":citation.quote(),"range":citation.byte_range(),"verified":check.is_ok(),"reread_text":check.as_ref().ok(),"verify_error":check.err().map(|error|format!("{error:?}"))})
        }).collect();
        json!({"text":claim.text(),"citations":citations})
    }).collect())
}

fn main() {
    let fixture = PathBuf::from(env::args_os().nth(1).expect("fixture directory"));
    let input: Value =
        serde_json::from_slice(&fs::read(fixture.join("input.json")).unwrap()).unwrap();
    let port = env::args()
        .nth(2)
        .map(|port| port.parse::<u16>().expect("generation trace port"))
        .unwrap_or(input["port"].as_u64().unwrap() as u16);
    let model = input["model"].as_str().unwrap();
    let digest = input["digest"].as_str().unwrap();
    let modes: Vec<_> = input["modes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mode| mode.as_str().unwrap())
        .collect();
    let cancel = Cancellation::default();
    let mut store = Store::at(&fixture.join("profile")).unwrap();
    let index = TextIndex::at(&fixture.join("index")).unwrap();
    let semantic = SemanticIndex::new(&index);
    let mut embedding = LocalOllama::new(input["embedding_port"].as_u64().unwrap() as u16);
    let mut generator = RecordedGenerator {
        inner: LocalOllamaGenerator::new(port, model, digest).unwrap(),
        replies: Vec::new(),
    };
    let mut rows = Vec::new();
    let mut indexes = Vec::new();
    for group in input["groups"].as_array().unwrap() {
        let name = group["name"].as_str().unwrap();
        let source = fixture.join("corpus").join(name).canonicalize().unwrap();
        let space = store.create_space(name).unwrap();
        let locations: Vec<_> = group["roots"]
            .as_array()
            .map(|roots| {
                roots
                    .iter()
                    .map(|root| source.join(root.as_str().unwrap()))
                    .collect()
            })
            .unwrap_or_else(|| vec![source.clone()]);
        for root in &locations {
            text_workspace::attach_root(&mut store, space, root).unwrap();
        }
        let roots = store.roots(space).unwrap();
        let start = Instant::now();
        let mut lexical_documents = 0;
        for root in &roots {
            lexical_documents += index.rebuild(&store, space, root, &cancel).unwrap().indexed;
        }
        let lexical_indexing_ms = milliseconds(start);
        let mut semantic_coverage = Value::Null;
        if modes.contains(&"hybrid") {
            let start = Instant::now();
            let coverage = semantic
                .rebuild(&store, space, &roots, &mut embedding, &cancel)
                .unwrap();
            semantic_coverage = json!({"indexing_ms":milliseconds(start),"documents":coverage.documents,"embedded_documents":coverage.embedded_documents,"chunks":coverage.chunks,"partial":coverage.partial});
        }
        let studio = Library::new(fixture.join(format!("studio-{name}")));
        studio.set_roots(&json!({"roots":locations})).unwrap();
        // Map the actual Studio result paths to the same verified source records.
        // No source is selected using an expected answer or reference paragraph.
        let mut catalog = BTreeMap::<String, TextHit>::new();
        let mut cursor = None;
        loop {
            let page = index
                .search_page(&store, space, "", cursor.as_ref(), 120, &cancel)
                .unwrap();
            for hit in page.search.hits {
                catalog.insert(source_path(&source, &hit.path()), hit);
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let mut collections = BTreeMap::new();
        if group["collect_sources"] == true {
            for root in &roots {
                let label = source_path(&source, &root.path);
                collections.insert(
                    label.clone(),
                    store.create_collection(space, &label).unwrap(),
                );
            }
            for hit in catalog.values() {
                let label = source_path(&source, &hit.root().path);
                text_workspace::register_indexed_text(
                    &index,
                    &mut store,
                    space,
                    hit,
                    Some(collections[&label]),
                    &cancel,
                )
                .unwrap();
            }
        }
        indexes.push(json!({"group":name,"lexical_indexing_ms":lexical_indexing_ms,"lexical_documents":lexical_documents,"authorized_sources":roots.len(),"source_collections":collections.len(),"semantic":semantic_coverage}));
        for case in group["cases"].as_array().unwrap() {
            let question = case["question"].as_str().unwrap();
            for mode in &modes {
                generator.replies.clear();
                let start = Instant::now();
                let hybrid;
                let hits;
                let evidence;
                let mut studio_scan = Value::Null;
                let keyword = mode.ends_with("keyword");
                let base_query = if keyword {
                    case["keyword_query"]
                        .as_str()
                        .expect("keyword mode needs a prespecified query")
                } else {
                    question
                };
                let source_context = case["source"].as_str();
                let query = if let Some(context) = source_context {
                    assert!(
                        collections.contains_key(context),
                        "provided source context must be uniformly collected"
                    );
                    format!(
                        "collection:{} {}",
                        serde_json::to_string(context).unwrap(),
                        base_query
                    )
                } else {
                    base_query.to_owned()
                };
                if *mode == "hybrid" {
                    hybrid = semantic
                        .search(
                            &store,
                            space,
                            HybridRequest {
                                query: &query,
                                roots: &roots,
                                limit: 120,
                                provider: Some(&mut embedding),
                            },
                            &cancel,
                        )
                        .unwrap();
                    assert!(
                        matches!(hybrid.status, SemanticStatus::Ready(_)),
                        "hybrid silently fell back"
                    );
                    hits = hybrid.page.search.hits;
                    evidence = hybrid.evidence;
                } else if mode.starts_with("studio-") {
                    let result = studio
                        .search_content(&json!({"query":base_query,"limit":100,"source":source_context.map(|context|source.join(context))}))
                        .unwrap();
                    let mut seen = std::collections::BTreeSet::new();
                    hits = result["matches"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|hit| hit["path"].as_str())
                        .map(|path| source_path(&source, Path::new(path)))
                        .filter(|path| seen.insert(path.clone()))
                        .map(|path| {
                            catalog
                                .get(&path)
                                .expect("Studio result must refer to the identical indexed corpus")
                                .clone()
                        })
                        .collect();
                    evidence = Vec::new();
                    studio_scan =
                        json!({"scanned":result["scanned"],"truncated":result["truncated"]});
                } else {
                    hits = index
                        .search_page(&store, space, &query, None, 120, &cancel)
                        .unwrap()
                        .search
                        .hits;
                    evidence = Vec::new();
                }
                let retrieval_ms = milliseconds(start);
                let paths: Vec<_> = hits
                    .iter()
                    .map(|hit| source_path(&source, &hit.path()))
                    .collect();
                let start = Instant::now();
                let prepared = PreparedSources::from_hits(
                    &semantic, &store, space, question, &hits, &evidence, &cancel,
                );
                let preparation_ms = milliseconds(start);
                let mut record = json!({"group":name,"id":case["id"],"mode":mode,"question":question,"expected":case["expected"],"gold":case["gold"],"retrieved_paths":paths,"retrieval_ms":retrieval_ms,"preparation_ms":preparation_ms,"studio_scan":studio_scan});
                record["retrieval_query"] = json!(base_query);
                record["given_source_context"] = case["source"].clone();
                record["qasper_annotations"] = case["qasper_annotations"].clone();
                match prepared {
                    Ok(prepared) => {
                        let passages:Vec<_> = prepared.passages().iter().map(|passage|json!({"path":source_path(&source,&passage.location().root_path().join(passage.location().relative_path())),"part":passage.location().part(),"range":passage.location().part().byte_range(),"text":passage.text()})).collect();
                        record["prepared_passages"] = json!(passages);
                        let start = Instant::now();
                        let answer = if input["native_answer"] == true {
                            prepared.answer(&semantic, &store, space, question, None, &cancel)
                        } else if input["skip_generation"] == true {
                            Ok(Generation::NoModel)
                        } else {
                            prepared.answer(
                                &semantic,
                                &store,
                                space,
                                question,
                                Some(&mut generator),
                                &cancel,
                            )
                        };
                        record["generation_ms"] = json!(milliseconds(start));
                        let start = Instant::now();
                        match answer {
                            Ok(Generation::Ready(output)) => {
                                record["status"] = json!("supported");
                                record["claims"] =
                                    claims(&output, &semantic, &store, space, &cancel, &source);
                            }
                            Ok(Generation::ConflictingEvidence(output)) => {
                                record["status"] = json!("conflicting");
                                record["claims"] =
                                    claims(&output, &semantic, &store, space, &cancel, &source);
                            }
                            Ok(Generation::InsufficientEvidence) => {
                                record["status"] = json!("insufficient")
                            }
                            Ok(Generation::NoEvidence) => record["status"] = json!("no_evidence"),
                            Ok(Generation::NoModel) => record["status"] = json!("no_model"),
                            Err(error) => {
                                record["status"] = json!("answer_error");
                                record["error"] = json!(format!("{error:?}"));
                            }
                        }
                        record["citation_verify_ms"] = json!(milliseconds(start));
                        record["generator_calls"] = json!(generator.replies);
                    }
                    Err(error) => {
                        record["status"] = json!("preparation_error");
                        record["error"] = json!(format!("{error:?}"));
                    }
                }
                eprintln!(
                    "qa group={name} id={} mode={mode} status={}",
                    case["id"], record["status"]
                );
                rows.push(record);
                // Publish a current receipt after each completed case so a long
                // model run retains completed authoritative observations.
                fs::write(
                    fixture.join("partial.json"),
                    json!({"indexes":indexes,"rows":rows}).to_string(),
                )
                .unwrap();
            }
        }
    }
    println!("{}", json!({"indexes":indexes,"rows":rows}));
}
