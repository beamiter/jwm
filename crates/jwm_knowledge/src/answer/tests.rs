use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use serde_json::json;

use crate::{
    markdown,
    semantic_index::{
        EmbeddingError, EmbeddingInput, EmbeddingModel, EmbeddingProvider, HybridRequest,
        SemanticStatus,
    },
    text_index::{INDEX_TEST, TextIndex},
    text_workspace::attach_root,
};

use super::*;

const QUOTE: &str = "Voyager 2 flew past Neptune on August 25, 1989.";
const QUESTION: &str = "Which planet did Voyager 2 fly past in 1989?";

struct Fixture {
    directory: PathBuf,
    path: PathBuf,
    file: OsString,
    store: Store,
    index: TextIndex,
    space: SpaceId,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("jwm-answer-{}", markdown::new_id().unwrap()));
        let path = directory.join("sources");
        fs::create_dir_all(&path).unwrap();
        let file = OsString::from_vec(b"mission-\xff.md".to_vec());
        fs::write(
            path.join(&file),
            format!("# Mission timeline\n\n{QUOTE}\n\nThe spacecraft took photographs.\n"),
        )
        .unwrap();
        let mut store = Store::at(&directory.join("profile")).unwrap();
        let space = store.create_space("Research fixture").unwrap();
        attach_root(&mut store, space, &path).unwrap();
        let index = TextIndex::at(&directory.join("index")).unwrap();
        Self {
            directory,
            path,
            file,
            store,
            index,
            space,
        }
    }

    fn rebuild(&self) {
        let _worker = INDEX_TEST.lock().unwrap();
        let roots = self.store.roots(self.space).unwrap();
        self.index
            .rebuild(&self.store, self.space, &roots[0], &Cancellation::default())
            .unwrap();
    }

    fn prepare(&self, query: &str) -> PreparedSources {
        let semantic = SemanticIndex::new(&self.index);
        let cancel = Cancellation::default();
        let search = semantic
            .search(
                &self.store,
                self.space,
                HybridRequest {
                    query,
                    roots: &self.store.roots(self.space).unwrap(),
                    limit: 6,
                    provider: None,
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(search.status, SemanticStatus::Disabled);
        PreparedSources::from_search(&semantic, &self.store, self.space, query, &search, &cancel)
            .unwrap()
    }

    fn answer(
        &self,
        prepared: &PreparedSources,
        generator: Option<&mut dyn LocalGenerator>,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
        prepared.answer(
            &SemanticIndex::new(&self.index),
            &self.store,
            self.space,
            QUESTION,
            generator,
            &Cancellation::default(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct Mock(String);

impl LocalGenerator for Mock {
    fn generate(
        &mut self,
        _: GenerationTask<'_>,
        passages: &[ModelPassage<'_>],
        _: &Cancellation,
    ) -> Result<String, GenerationError> {
        assert_eq!(passages[0].id, 1);
        assert!(passages[0].text.contains(QUOTE));
        assert!(!passages[0].text.contains("mission-"));
        Ok(self.0.clone())
    }
}

fn fact() -> Mock {
    Mock(json!({"claims":[{"quote":QUOTE,"sources":[1]}]}).to_string())
}

#[test]
fn semantically_retrieved_passages_keep_their_confirmed_location() {
    struct Embed;
    impl EmbeddingProvider for Embed {
        fn model(&self) -> EmbeddingModel {
            EmbeddingModel::new("Answer fixture", "fixture-v1", 2).unwrap()
        }

        fn embed(
            &mut self,
            _: EmbeddingInput,
            inputs: &[&str],
            _: &Cancellation,
        ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
            Ok(vec![vec![1.0, 0.0]; inputs.len()])
        }
    }

    let fixture = Fixture::new();
    fixture.rebuild();
    let semantic = SemanticIndex::new(&fixture.index);
    let roots = fixture.store.roots(fixture.space).unwrap();
    let cancel = Cancellation::default();
    let mut embed = Embed;
    semantic
        .rebuild(&fixture.store, fixture.space, &roots, &mut embed, &cancel)
        .unwrap();
    let search = semantic
        .search(
            &fixture.store,
            fixture.space,
            HybridRequest {
                query: "outer-planet flyby",
                roots: &roots,
                limit: 6,
                provider: Some(&mut embed),
            },
            &cancel,
        )
        .unwrap();
    assert!(matches!(search.status, SemanticStatus::Ready(_)));
    assert_eq!(search.evidence.len(), 1);
    let expected_part = search.evidence[0].part();
    let prepared = PreparedSources::from_search(
        &semantic,
        &fixture.store,
        fixture.space,
        QUESTION,
        &search,
        &cancel,
    )
    .unwrap();
    assert_eq!(prepared.passages()[0].location().part(), expected_part);
    assert!(matches!(
        fixture.answer(&prepared, Some(&mut fact())).unwrap(),
        Generation::Ready(_)
    ));
}

#[test]
fn pdf_answer_points_to_the_verified_physical_page() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    const PDF: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
    struct PdfModel;
    impl LocalGenerator for PdfModel {
        fn generate(
            &mut self,
            _: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            assert_eq!(passages[0].text, "Rotated evidence");
            Ok(r#"{"claims":[{"quote":"Rotated evidence","sources":[1]}]}"#.to_owned())
        }
    }
    let fixture = Fixture::new();
    fs::write(fixture.path.join("original.pdf"), PDF).unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Rotated evidence");
    let Generation::Ready(claims) = fixture.answer(&prepared, Some(&mut PdfModel)).unwrap() else {
        panic!("expected a cited PDF passage");
    };
    let citation = &claims[0].citations()[0];
    assert_eq!(
        citation.location().relative_path(),
        Path::new("original.pdf")
    );
    assert_eq!(citation.location().part().page(), Some(2));
    assert_eq!(citation.byte_range(), Some(0.."Rotated evidence".len()));
    assert_eq!(
        citation
            .read(
                &SemanticIndex::new(&fixture.index),
                &fixture.store,
                fixture.space,
                &Cancellation::default()
            )
            .unwrap(),
        "Rotated evidence"
    );
}

#[test]
fn verified_citations_survive_serialization_and_unchanged_reindex_but_not_stale_or_revoked_sources()
{
    let fixture = Fixture::new();
    fixture.rebuild();
    let prepared = fixture.prepare("Neptune");
    assert_eq!(prepared.passages().len(), 1);
    assert_eq!(
        fixture.answer(&prepared, None).unwrap(),
        Generation::NoModel
    );
    assert!(matches!(
        fixture
            .answer(&fixture.prepare("unrelated-search"), Some(&mut fact()))
            .unwrap(),
        Generation::NoEvidence
    ));
    let Generation::Ready(claims) = fixture.answer(&prepared, Some(&mut fact())).unwrap() else {
        panic!("expected a cited quote");
    };
    assert_eq!(claims[0].text(), QUOTE);
    let citation = claims[0].citations()[0].clone();
    let bytes = serde_json::to_vec(&citation).unwrap();
    let citation: Citation = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        citation.location().relative_path(),
        Path::new(&fixture.file)
    );
    assert_eq!(citation.location().part().page(), None);
    let content = fs::read_to_string(fixture.path.join(&fixture.file)).unwrap();
    assert_eq!(&content[citation.byte_range().unwrap()], QUOTE);

    fs::write(
        fixture.path.join("other.md"),
        "An unrelated new document.\n",
    )
    .unwrap();
    fixture.rebuild();
    let new_index = TextIndex::at(&fixture.directory.join("index")).unwrap();
    let new_store = Store::at(&fixture.directory.join("profile")).unwrap();
    let reopened = SemanticIndex::new(&new_index);
    let cancel = Cancellation::default();
    assert!(
        citation
            .read(&reopened, &new_store, fixture.space, &cancel)
            .unwrap()
            .contains(QUOTE)
    );
    let other_space = fixture.store.create_space("Other space").unwrap();
    let mut other_store = Store::at(&fixture.directory.join("profile")).unwrap();
    attach_root(&mut other_store, other_space, &fixture.path).unwrap();
    assert!(matches!(
        citation.read(&reopened, &other_store, other_space, &cancel),
        Err(AnswerError::Evidence(TextIndexError::RootNotAuthorized))
    ));
    fs::write(
        fixture.path.join(&fixture.file),
        format!("An edit. {QUOTE}\n"),
    )
    .unwrap();
    assert!(matches!(
        citation.read(&reopened, &new_store, fixture.space, &cancel),
        Err(AnswerError::Evidence(TextIndexError::HitExpired))
    ));
    fixture
        .store
        .revoke_root(fixture.space, &fixture.path)
        .unwrap();
    attach_root(&mut other_store, fixture.space, &fixture.path).unwrap();
    assert!(matches!(
        citation.read(&reopened, &new_store, fixture.space, &cancel),
        Err(AnswerError::Evidence(TextIndexError::RootNotAuthorized))
    ));
}

#[test]
fn strict_output_rejects_bad_claims_and_metadata_and_checks_sources_after_generation() {
    let fixture = Fixture::new();
    fs::write(
        fixture.path.join(&fixture.file),
        format!("{QUOTE}\nbanana\n"),
    )
    .unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Neptune");
    for rejected in [
        json!({"claims":[{"quote":"It flew past Jupiter.","sources":[1]}]}),
        json!({"claims":[{"quote":QUOTE,"sources":[700]}]}),
        json!({"claims":[{"quote":QUOTE,"sources":[1,1]}]}),
        json!({"claims":[{"text":"A false paraphrase","quote":QUOTE,"sources":[1]}]}),
        json!({"claims":[{"quote":QUOTE,"sources":[]}]}),
        json!({"claims":[{"quote":"ana","sources":[1]}]}),
    ] {
        assert!(matches!(
            fixture.answer(&prepared, Some(&mut Mock(rejected.to_string()))),
            Err(AnswerError::InvalidAnswer)
        ));
    }
    assert_eq!(
        fixture
            .answer(&prepared, Some(&mut Mock(r#"{"claims":[]}"#.to_owned())))
            .unwrap(),
        Generation::InsufficientEvidence
    );
    let metadata = json!({"summary":[{"quote":QUOTE,"sources":[1]}],"tags":[{"tag":"Neptune","quote":QUOTE,"source":1}]});
    let index = SemanticIndex::new(&fixture.index);
    let Generation::Ready(suggestions) = prepared
        .suggest_metadata(
            &index,
            &fixture.store,
            fixture.space,
            Some(&mut Mock(metadata.to_string())),
            &Cancellation::default(),
        )
        .unwrap()
    else {
        panic!("expected a draft");
    };
    assert_eq!(suggestions.tags[0].tag, "Neptune");
    assert_eq!(suggestions.summary[0].text(), QUOTE);
    let invalid_tag = json!({"summary":[],"tags":[{"tag":"Jupiter","quote":QUOTE,"source":1}]});
    assert!(matches!(
        prepared.suggest_metadata(
            &index,
            &fixture.store,
            fixture.space,
            Some(&mut Mock(invalid_tag.to_string())),
            &Cancellation::default()
        ),
        Err(AnswerError::InvalidAnswer)
    ));
    assert!(
        fixture
            .store
            .documents(fixture.space, None)
            .unwrap()
            .is_empty()
    );

    struct EditWhileGenerating(PathBuf);
    impl LocalGenerator for EditWhileGenerating {
        fn generate(
            &mut self,
            task: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            cancel: &Cancellation,
        ) -> Result<String, GenerationError> {
            fs::write(&self.0, format!("File modified mid-answer.\n{QUOTE}\n")).unwrap();
            fact().generate(task, passages, cancel)
        }
    }
    let mut editing = EditWhileGenerating(fixture.path.join(&fixture.file));
    assert!(matches!(
        fixture.answer(&prepared, Some(&mut editing)),
        Err(AnswerError::Evidence(TextIndexError::HitExpired))
    ));
}

#[test]
fn cloud_enabled_ollama_is_refused_before_sending_passages() {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut client, _) = socket.accept().unwrap();
        let line = BufReader::new(&client).lines().next().unwrap().unwrap();
        assert_eq!(line, "GET /api/status HTTP/1.1");
        let body = r#"{"cloud":{"disabled":false}}"#;
        write!(
            client,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let mut provider =
        LocalOllamaGenerator::new(port, "local-model:latest", &"a".repeat(64)).unwrap();
    let result = provider.generate(
        GenerationTask::Answer { question: QUESTION },
        &[ModelPassage { id: 1, text: QUOTE }],
        &Cancellation::default(),
    );
    assert!(matches!(
        result,
        Err(GenerationError::Unavailable(
            "Ollama cloud must be disabled"
        ))
    ));
    server.join().unwrap();
}

#[test]
#[ignore = "requires a configured, cloud-disabled local Ollama generating model"]
fn local_ollama_answers_with_an_exact_verifiable_quote() {
    let port = std::env::var("JWM_ANSWER_OLLAMA_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let model = std::env::var("JWM_ANSWER_OLLAMA_MODEL").unwrap();
    let digest = std::env::var("JWM_ANSWER_OLLAMA_DIGEST").unwrap();
    let fixture = Fixture::new();
    fixture.rebuild();
    let prepared = fixture.prepare("Neptune");
    let mut provider = LocalOllamaGenerator::new(port, &model, &digest).unwrap();
    let Generation::Ready(claims) = fixture.answer(&prepared, Some(&mut provider)).unwrap() else {
        panic!("expected a local cited answer");
    };
    let claim = claims
        .iter()
        .find(|claim| claim.text().contains("Neptune"))
        .expect("the answer names the verified planet");
    let reread = claim.citations()[0]
        .read(
            &SemanticIndex::new(&fixture.index),
            &fixture.store,
            fixture.space,
            &Cancellation::default(),
        )
        .unwrap();
    assert!(reread.contains(claim.text()));
    eprintln!("{model} supplied verified claim: {}", claim.text());
}
