//! Same product generator over frozen, individually verified PDF passages.

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    answer::{AnswerError, Claim, Generation, LocalOllamaGenerator, PreparedSources},
    semantic_index::{SemanticIndex, SemanticPart},
    store::{SpaceId, Store},
    text_index::{TextHit, TextIndex},
    text_workspace,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

#[derive(Deserialize)]
struct Passage {
    path: String,
    part: SemanticPart,
    text: String,
}

#[derive(Deserialize)]
struct Arm {
    name: String,
    passages: Vec<Passage>,
    reserve_source_id: Option<u32>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    question: String,
    pdf: String,
    arms: Vec<Arm>,
}

#[derive(Deserialize)]
struct Input {
    model: String,
    digest: String,
    port: u16,
    workers: usize,
    cases: Vec<Case>,
    #[serde(default)]
    shared_corpus: bool,
    #[serde(default)]
    shared_pdfs: Vec<String>,
}

struct Job {
    id: String,
    question: String,
    pdf: String,
    space: SpaceId,
    arms: Vec<(String, PreparedSources)>,
}

fn record(
    result: Result<Generation<Vec<Claim>>, AnswerError>,
    semantic: &SemanticIndex<'_>,
    store: &Store,
    space: SpaceId,
    cancel: &Cancellation,
) -> Value {
    let (status, claims) = match result {
        Ok(Generation::Ready(claims)) => ("supported", claims),
        Ok(Generation::ConflictingEvidence(claims)) => ("conflicting", claims),
        Ok(Generation::InsufficientEvidence) => ("insufficient", Vec::new()),
        Ok(Generation::NoEvidence) => ("no_evidence", Vec::new()),
        Ok(Generation::NoModel) => ("no_model", Vec::new()),
        Err(error) => {
            let status = match error {
                AnswerError::Model(_) => "model_error",
                AnswerError::Evidence(_) | AnswerError::CitationExpired => "source_mismatch",
                _ => "invalid_answer",
            };
            return json!({"status":status,"error":format!("{error:?}"),"claims":[]});
        }
    };
    let claims: Vec<_> = claims.iter().map(|claim| {
        let citations: Vec<_> = claim.citations().iter().map(|citation| {
            let check = citation.read(semantic, store, space, cancel);
            json!({
                "path":citation.location().relative_path(), "part":citation.location().part(),
                "quote":citation.quote(), "range":citation.byte_range(), "verified":check.is_ok(),
                "reread_text":check.as_ref().ok(), "verify_error":check.err().map(|error|format!("{error:?}")),
            })
        }).collect();
        let mut record = json!({"text":claim.text(), "citations":citations, "table_field":claim.table_field(),
            "table_calculation":claim.table_calculation(), "table_selection":claim.table_selection()});
        if let (Some(focus), Some(offset), Some(cite)) = (claim.focused_text(), claim.focus_range_in_quote(), claim.citations().first())
            && let Some(original) = cite.byte_range()
        {
            record["focus"] = json!({"text":focus,"range_in_quote":offset,
                "physical_range":original.start + offset.start..original.start + offset.end,
                "path":cite.location().relative_path(),"part":cite.location().part(),
                "verified":record["citations"][0]["verified"]});
        }
        record
    }).collect();
    json!({"status":status,"claims":claims})
}

fn prepare(
    fixture: &Path,
    cases: Vec<Case>,
    shared_corpus: bool,
    shared_pdfs: &[String],
    cancel: &Cancellation,
) -> VecDeque<Job> {
    let mut store = Store::at(&fixture.join("profile")).unwrap();
    let index = TextIndex::at(&fixture.join("index")).unwrap();
    let semantic = SemanticIndex::new(&index);
    let mut catalog = BTreeMap::new();
    let expected: BTreeSet<_> = cases.iter().map(|case| case.pdf.as_str()).collect();
    let groups = if shared_corpus {
        let shared: BTreeSet<_> = shared_pdfs.iter().map(String::as_str).collect();
        assert_eq!(shared.len(), shared_pdfs.len());
        assert!(
            expected.is_subset(&shared),
            "selected paper outside the frozen corpus"
        );
        vec![("shared", shared)]
    } else {
        expected
            .into_iter()
            .map(|pdf| {
                let name = pdf.strip_suffix(".pdf").expect("PDF name required");
                (name, BTreeSet::from([pdf]))
            })
            .collect()
    };
    for (name, papers) in groups {
        let path = fixture.join("corpus").join(name).canonicalize().unwrap();
        let space = store.create_space(name).unwrap();
        text_workspace::attach_root(&mut store, space, &path).unwrap();
        let roots = store.roots(space).unwrap();
        let scan = index.rebuild(&store, space, &roots[0], cancel).unwrap();
        assert_eq!(
            scan.indexed as usize,
            papers.len(),
            "complete frozen corpus required"
        );
        let mut cursor = None;
        let mut indexed = BTreeMap::<String, TextHit>::new();
        loop {
            let page = index
                .search_page(&store, space, "", cursor.as_ref(), 64, cancel)
                .unwrap();
            for hit in page.search.hits {
                let path = hit.relative_path().to_str().expect("frozen PDF name");
                assert!(papers.contains(path), "unexpected PDF: {path}");
                assert!(indexed.insert(path.to_owned(), hit).is_none());
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(indexed.len(), papers.len());
        catalog.extend(indexed.into_iter().map(|(path, hit)| (path, (space, hit))));
    }
    cases
        .into_iter()
        .map(|case| {
            let space = catalog[&case.pdf].0;
            let arms = case
                .arms
                .into_iter()
                .map(|arm| {
                    let parts: Vec<_> = arm
                        .passages
                        .into_iter()
                        .map(|p| {
                            let (passage_space, hit) = &catalog[&p.path];
                            assert_eq!(*passage_space, space, "source outside the frozen scope");
                            (hit, p.part, p.text)
                        })
                        .collect();
                    let prepared = PreparedSources::benchmark_from_parts(
                        &semantic,
                        &store,
                        space,
                        &parts,
                        arm.reserve_source_id,
                        cancel,
                    )
                    .unwrap_or_else(|error| {
                        panic!(
                            "Frozen context differs for {} / {}: {error:?}",
                            case.id, arm.name
                        )
                    });
                    (arm.name, prepared)
                })
                .collect();
            Job {
                id: case.id,
                question: case.question,
                pdf: case.pdf,
                space,
                arms,
            }
        })
        .collect()
}

fn replay(fixture: &Path, pending: &Mutex<VecDeque<Job>>, model: &str, digest: &str, port: u16) {
    let store = Store::at(&fixture.join("profile")).unwrap();
    let index = TextIndex::at(&fixture.join("index")).unwrap();
    let semantic = SemanticIndex::new(&index);
    let cancel = Cancellation::default();
    let mut model = LocalOllamaGenerator::new(port, model, digest).unwrap();
    loop {
        let job = pending.lock().unwrap().pop_front();
        let Some(job) = job else { break };
        for (position, (arm, prepared)) in job.arms.into_iter().enumerate() {
            let prepared_passages: Vec<_> = prepared.display_passages().map(|passage| {
                json!({"path":passage.location().relative_path(),"part":passage.location().part(),"text":passage.text()})
            }).collect();
            let native = record(
                prepared.answer(&semantic, &store, job.space, &job.question, None, &cancel),
                &semantic,
                &store,
                job.space,
                &cancel,
            );
            let start = Instant::now();
            let answer = prepared.benchmark_answer_with_model(
                &semantic,
                &store,
                job.space,
                &job.question,
                &mut model,
                &cancel,
            );
            let generation_ms = start.elapsed().as_secs_f64() * 1000.0;
            let trace = model.take_trace();
            let mut row = record(answer, &semantic, &store, job.space, &cancel);
            row["id"] = json!(job.id);
            row["question"] = json!(job.question);
            row["pdf"] = json!(job.pdf);
            row["arm"] = json!(arm);
            row["position"] = json!(position);
            row["native_status"] = native["status"].clone();
            row["native"] = native;
            row["generated"] = json!(!trace.is_empty());
            row["generator_calls"] = json!(trace.len());
            row["generation_ms"] = json!(generation_ms);
            row["prepared_passages"] = json!(prepared_passages);
            row["reserve_source_id"] = json!(prepared.reserve_source_id());
            row["request_trace"] = json!(trace);
            let mut output = io::stdout().lock();
            serde_json::to_writer(&mut output, &row).unwrap();
            writeln!(output).unwrap();
            output.flush().unwrap();
        }
    }
}

fn main() {
    let fixture = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .expect("fixture directory");
    let input: Input =
        serde_json::from_slice(&fs::read(fixture.join("input.json")).unwrap()).unwrap();
    let cancel = Cancellation::default();
    let questions = input.cases.len();
    let contexts = input
        .cases
        .iter()
        .map(|case| case.arms.len())
        .sum::<usize>();
    let pending = prepare(
        &fixture,
        input.cases,
        input.shared_corpus,
        &input.shared_pdfs,
        &cancel,
    );
    assert_eq!(pending.len(), questions);
    assert_eq!(
        pending.iter().map(|job| job.arms.len()).sum::<usize>(),
        contexts
    );
    eprintln!(
        "Verified all {contexts} frozen contexts against their indexed original PDF byte ranges."
    );
    if env::args().any(|arg| arg == "--preflight-only") {
        return;
    }
    let pending = Mutex::new(pending);
    std::thread::scope(|scope| {
        for _ in 0..input.workers {
            scope.spawn(|| replay(&fixture, &pending, &input.model, &input.digest, input.port));
        }
    });
}
