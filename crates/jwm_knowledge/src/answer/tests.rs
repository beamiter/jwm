use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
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
        self.rebuild_while_locked();
    }

    fn rebuild_while_locked(&self) {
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
fn shared_quote_witness_preserves_utf8_offsets_and_rejects_overlapping_ambiguity() {
    assert_eq!(quote_offset("前缀 café 后缀", "café"), Some(7..12));
    assert!(quote_offset("banana", "ana").is_none());
    assert!(quote_offset("éé", "é").is_none());
    assert!(quote_offset("", "").is_none());
    assert!(quote_offset("some text", " ").is_none());
    assert!(
        quote_offset(
            &"x".repeat(MAX_QUOTE_BYTES + 1),
            &"x".repeat(MAX_QUOTE_BYTES + 1)
        )
        .is_none()
    );
}

#[test]
fn late_lexical_hit_prepares_its_actual_passage_and_verifies_the_deep_citation() {
    let fixture = Fixture::new();
    let prefix = "Unrelated research details.\n".repeat(8_000);
    assert!(prefix.len() > jwm_file_core::TEXT_PREVIEW_LIMIT);
    fs::write(
        fixture.path.join(&fixture.file),
        format!("# Long mission record\n{prefix}{QUOTE}\n"),
    )
    .unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Neptune");
    assert_eq!(prepared.passages().len(), 1);
    assert!(prepared.passages()[0].text().contains(QUOTE));
    let Generation::Ready(claims) = fixture.answer(&prepared, Some(&mut fact())).unwrap() else {
        panic!("the lexical match must supply the quoted deep source passage");
    };
    let citation = &claims[0].citations()[0];
    assert!(citation.byte_range().unwrap().start > jwm_file_core::TEXT_PREVIEW_LIMIT);
    let stored = serde_json::to_string(citation).unwrap();
    let reopened: Citation = serde_json::from_str(&stored).unwrap();
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    assert!(
        reopened
            .read(&semantic, &fixture.store, fixture.space, &cancel)
            .unwrap()
            .contains(QUOTE)
    );
    assert!(matches!(
        fixture.answer(
            &prepared,
            Some(&mut Mock(
                json!({"claims":[{
                    "quote":"Voyager 2 had a mass of 825 kilograms.", "sources":[1]
                }]})
                .to_string()
            ))
        ),
        Err(AnswerError::InvalidAnswer)
    ));
    let body = fs::read_to_string(fixture.path.join(&fixture.file)).unwrap();
    fs::write(
        fixture.path.join(&fixture.file),
        format!("{body}\nNew revision\n"),
    )
    .unwrap();
    assert!(
        reopened
            .read(&semantic, &fixture.store, fixture.space, &cancel)
            .is_err()
    );
}

#[test]
fn english_question_selects_a_deep_passage_by_its_original_inflected_tokens() {
    let fixture = Fixture::new();
    let prefix = "Other teams studied.\n".repeat(8_000);
    assert!(prefix.len() > jwm_file_core::TEXT_PREVIEW_LIMIT);
    let source = "Leena studied and reconciled.";
    fs::write(
        fixture.path.join(&fixture.file),
        format!("{prefix}{source}\n"),
    )
    .unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Who studies and reconciles?");
    let first = &prepared.passages()[0];
    assert!(first.text().contains(source));
    assert!(first.location().part().byte_range().start > jwm_file_core::TEXT_PREVIEW_LIMIT);
}

#[test]
fn distant_evidence_in_one_document_survives_other_ranked_sources_and_the_byte_budget() {
    const QUERY: &str = "What timeout applies to the Atlas build worker?";
    const FIRST: &str = "The Atlas build worker timeout is 60 seconds.";
    const SECOND: &str = "The Atlas build worker timeout is 120 seconds.";
    let fixture = Fixture::new();
    let filler =
        "Formatting and numbering are part of a standard maintenance appendix.\n".repeat(80);
    let source = format!("# Atlas build worker\n{FIRST}\n{filler}\n{SECOND}\n");
    let path = fixture.path.join(&fixture.file);
    fs::write(&path, &source).unwrap();
    for i in 0..5 {
        fs::write(
            fixture.path.join(format!("review-{i}.md")),
            format!("# Incident review {i}\nTimeout handling is logged.\n{filler}"),
        )
        .unwrap();
    }
    fixture.rebuild();
    let prepared = fixture.prepare(QUERY);
    assert!(prepared.passages().len() <= MAX_SOURCES);
    assert!(
        prepared
            .passages()
            .iter()
            .map(|passage| passage.text().len())
            .sum::<usize>()
            <= MAX_SOURCE_BYTES
    );
    assert!(
        prepared
            .passages()
            .iter()
            .any(|passage| passage.location().relative_path() != Path::new(&fixture.file))
    );

    struct ConflictingModel;
    impl LocalGenerator for ConflictingModel {
        fn generate(
            &mut self,
            task: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            assert_eq!(task, GenerationTask::Answer { question: QUERY });
            let source = |quote| {
                passages
                    .iter()
                    .find(|passage| passage.text.contains(quote))
                    .unwrap()
                    .id
            };
            let first = source(FIRST);
            let second = source(SECOND);
            assert_ne!(
                first, second,
                "the conflicting quotes are too far apart for one passage"
            );
            Ok(json!({"assessment":"conflicting","claims":[
                {"quote": FIRST, "sources":[first]},
                {"quote": SECOND, "sources":[second]},
            ]})
            .to_string())
        }
    }
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let Generation::ConflictingEvidence(claims) = prepared
        .answer(
            &semantic,
            &fixture.store,
            fixture.space,
            QUERY,
            Some(&mut ConflictingModel),
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected conflicting evidence");
    };
    for (claim, quote) in claims.iter().zip([FIRST, SECOND]) {
        let citation = &claim.citations()[0];
        assert_eq!(
            citation.location().relative_path(),
            Path::new(&fixture.file)
        );
        assert_eq!(&source[citation.byte_range().unwrap()], quote);
        assert!(
            citation
                .read(&semantic, &fixture.store, fixture.space, &cancel)
                .unwrap()
                .contains(quote)
        );
    }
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
    let answer_question = format!("{QUESTION} {}", "extra context ".repeat(20));
    assert!(answer_question.len() > jwm_content_index::SEARCH_QUERY_MAX_BYTES);
    let prepared = PreparedSources::from_search(
        &semantic,
        &fixture.store,
        fixture.space,
        &answer_question,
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
fn an_overlapping_window_contributes_only_new_source_bytes() {
    struct LateMatch;
    impl EmbeddingProvider for LateMatch {
        fn model(&self) -> EmbeddingModel {
            EmbeddingModel::new("Late passage fixture", "fixture-v1", 2).unwrap()
        }

        fn embed(
            &mut self,
            input: EmbeddingInput,
            texts: &[&str],
            _: &Cancellation,
        ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
            Ok(texts
                .iter()
                .map(|text| {
                    if matches!(input, EmbeddingInput::Query)
                        || text.contains("late-semantic-anchor")
                    {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    let fixture = Fixture::new();
    let filler = "Unrelated observations.\n".repeat(54);
    let body = format!("# Mission timeline\n\n{QUOTE}\n{filler}\nlate-semantic-anchor\n");
    fs::write(fixture.path.join(&fixture.file), &body).unwrap();
    fixture.rebuild();
    let semantic = SemanticIndex::new(&fixture.index);
    let roots = fixture.store.roots(fixture.space).unwrap();
    let cancel = Cancellation::default();
    let mut model = LateMatch;
    semantic
        .rebuild(&fixture.store, fixture.space, &roots, &mut model, &cancel)
        .unwrap();
    let search = semantic
        .search(
            &fixture.store,
            fixture.space,
            HybridRequest {
                query: QUESTION,
                roots: &roots,
                limit: 6,
                provider: Some(&mut model),
            },
            &cancel,
        )
        .unwrap();
    let prepared = PreparedSources::from_search(
        &semantic,
        &fixture.store,
        fixture.space,
        QUESTION,
        &search,
        &cancel,
    )
    .unwrap();
    let [primary, added] = prepared.passages() else {
        panic!("the overlapping lexical window should contribute its unseen bytes");
    };
    assert!(primary.text().contains("late-semantic-anchor"));
    assert!(added.text().contains(QUOTE));
    let range = added.location().part().byte_range();
    assert!(range.end <= primary.location().part().byte_range().start);
    assert_eq!(added.text(), &body[range]);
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
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    fs::write(fixture.path.join("original.pdf"), PDF).unwrap();
    fixture.rebuild_while_locked();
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
fn answers_can_cite_an_exact_row_on_a_physical_pdf_table_page() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    const PDF: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/column-table.pdf");
    const QUESTION: &str = "Why does Table 3 present scores by language?";
    struct TableModel;
    impl LocalGenerator for TableModel {
        fn generate(
            &mut self,
            _: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            let (source, row) = passages
                .iter()
                .find_map(|passage| {
                    passage
                        .text
                        .lines()
                        .find(|line| {
                            line.split_whitespace()
                                .eq(["Beacon", "model", "70.2", "71.3", "72.4"])
                        })
                        .map(|row| (passage.id, row.trim()))
                })
                .expect("the ordered row and its values reach the model");
            Ok(
                json!({"assessment":"supported","claims":[{"quote":row,"sources":[source]}]})
                    .to_string(),
            )
        }
    }
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let path = fixture.path.join("metrics.pdf");
    fs::write(&path, PDF).unwrap();
    fixture.rebuild_while_locked();
    let prepared = fixture.prepare(&format!("type:pdf {QUESTION}"));
    assert_eq!(prepared.passages().len(), 1);
    assert_eq!(
        prepared.passages()[0].location().part().table_index(),
        Some(0)
    );
    let missing =
        fixture.prepare("type:pdf What are the baseline macro F1 scores by language in Table 8?");
    assert!(
        missing
            .passages()
            .iter()
            .all(|passage| passage.location().part().table_index().is_none())
    );
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let Generation::Ready(claims) = prepared
        .answer(
            &semantic,
            &fixture.store,
            fixture.space,
            QUESTION,
            Some(&mut TableModel),
            &cancel,
        )
        .unwrap()
    else {
        panic!("the exact row should produce a verified claim");
    };
    let citation: Citation =
        serde_json::from_slice(&serde_json::to_vec(&claims[0].citations()[0]).unwrap()).unwrap();
    assert_eq!(
        citation.location().relative_path(),
        Path::new("metrics.pdf")
    );
    assert_eq!(citation.location().part().page(), Some(2));
    assert_eq!(citation.location().part().table_index(), Some(0));
    let reread = citation
        .read(&semantic, &fixture.store, fixture.space, &cancel)
        .unwrap();
    let location = citation.location().part().byte_range();
    let row = citation.byte_range().unwrap();
    assert_eq!(
        &reread[row.start - location.start..row.end - location.start],
        claims[0].text()
    );
    assert!(
        claims[0]
            .text()
            .split_whitespace()
            .eq(["Beacon", "model", "70.2", "71.3", "72.4"])
    );
    fs::write(&path, [PDF, b"\n% source revision changed\n"].concat()).unwrap();
    assert!(
        citation
            .read(&semantic, &fixture.store, fixture.space, &cancel)
            .is_err()
    );
}

#[test]
fn pdf_table_lookup_without_a_model_binds_the_french_cell_and_exact_value() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let pdf = include_bytes!("../../../jwm_pdf/tests/fixtures/column-table.pdf");
    fs::write(fixture.path.join("metrics.pdf"), pdf).unwrap();
    fixture.rebuild_while_locked();
    let index = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let question = "In Table 3, what is the French macro F1 score for Beacon model?";
    let sources = fixture.prepare(&format!("type:pdf {question}"));
    let Generation::Ready(claims) = sources
        .answer(
            &index,
            &fixture.store,
            fixture.space,
            question,
            None,
            &cancel,
        )
        .unwrap()
    else {
        panic!("the aligned French cell is provable without a generator");
    };
    assert_eq!(claims.len(), 1);
    let label = claims[0].table_field().unwrap();
    assert_eq!(
        (&*label.row, &*label.column, claims[0].text()),
        ("Beacon model", "FR", "71.3")
    );
    let citation = &claims[0].citations()[0];
    assert_eq!(citation.location().part().page(), Some(2));
    assert!(citation.location().part().table_index().is_some());
    let table = citation
        .read(&index, &fixture.store, fixture.space, &cancel)
        .unwrap();
    assert_eq!(&table[citation.quote_range_in_passage().unwrap()], "71.3");

    for bad in [
        "In Table 3, what is the Spanish macro F1 score for Beacon model?",
        "In Table 3, what is the French median score for Beacon model?",
        "What is the French score for Beacon model in Table 19?",
    ] {
        let sources = fixture.prepare(&format!("type:pdf {bad}"));
        let result = sources
            .answer(&index, &fixture.store, fixture.space, bad, None, &cancel)
            .unwrap();
        assert!(
            matches!(
                result,
                Generation::InsufficientEvidence | Generation::NoEvidence
            ),
            "{bad}: {result:?}"
        );
    }
}

#[test]
fn pdf_multipart_extrema_compare_all_rows_with_page_local_citations() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let file = fixture.path.join("scores.pdf");
    let pdf = include_bytes!("../../../jwm_pdf/tests/fixtures/table-multipart.pdf");
    fs::write(&file, pdf).unwrap();
    fixture.rebuild_while_locked();
    let index = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let ask = |question: &str| {
        fixture
            .prepare(&format!("type:pdf {question}"))
            .answer(
                &index,
                &fixture.store,
                fixture.space,
                question,
                None,
                &cancel,
            )
            .unwrap()
    };
    let mut saved = None;
    for (question, operation, scope, count, row, value, page) in [
        (
            "In the complete Table 8 across both parts, what is the maximum Score (points), and which nodes attain it?",
            TableExtremumKind::Maximum,
            TableSelectionScope::WholeColumn,
            80,
            "Node080",
            "999",
            2,
        ),
        (
            "In Table 8, which node has the minimum Score (points)?",
            TableExtremumKind::Minimum,
            TableSelectionScope::WholeColumn,
            80,
            "Node001",
            "1",
            1,
        ),
        (
            "In Table 8, among Node002 and Node079, which node has the highest Score (points)?",
            TableExtremumKind::Maximum,
            TableSelectionScope::NamedValues,
            2,
            "Node079",
            "79",
            2,
        ),
    ] {
        let result = ask(question);
        let Generation::Ready(claims) = result else {
            panic!("expected a proven multipart selection for {question}: {result:?}");
        };
        let [claim] = claims.as_slice() else {
            panic!("expected one winner for {question}");
        };
        assert_eq!(claim.table_field().unwrap().row, row);
        assert_eq!(claim.table_field().unwrap().column, "Score (points)");
        assert_eq!(claim.text(), value);
        assert_eq!(
            claim.table_selection(),
            Some(&TableSelection {
                operation,
                table: 8,
                scope,
                compared: count,
                winners: 1,
                parts: vec![
                    TableSelectionPart { page: 1, rows: 40 },
                    TableSelectionPart { page: 2, rows: 40 }
                ],
            })
        );
        let primary = &claim.citations()[0];
        assert_eq!(primary.location().part().page(), Some(page));
        assert!(primary.location().part().table_index().is_some());
        let read = |citation: &Citation| {
            citation
                .read(&index, &fixture.store, fixture.space, &cancel)
                .unwrap()
        };
        let original = read(primary);
        let range = primary.quote_range_in_passage().unwrap();
        assert_eq!(&original[range.clone()], value);
        assert!(
            original[..range.start]
                .lines()
                .last()
                .unwrap()
                .contains(row)
        );
        for part in 1..=2 {
            assert!(claim.citations().iter().skip(1).any(|citation| {
                citation.location().part().page() == Some(part)
                    && citation.location().part().table_index().is_some()
                    && read(citation).contains(&format!("part {part} of 2"))
            }));
        }
        assert!(
            claim
                .citations()
                .iter()
                .any(|citation| read(citation).contains("End of Table 8"))
        );
        saved = Some(primary.clone());
    }
    for question in [
        "What is the maximum Score (points) in part 1 of Table 8 only?",
        "What is the maximum Score (points) in Table 8 across 3 parts?",
    ] {
        assert!(
            matches!(ask(question), Generation::InsufficientEvidence),
            "{question}"
        );
    }
    fs::write(file, b"changed PDF").unwrap();
    assert!(
        saved
            .unwrap()
            .read(&index, &fixture.store, fixture.space, &cancel)
            .is_err()
    );
}

#[test]
fn pdf_extrema_select_all_ties_or_only_the_named_candidates() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let file = fixture.path.join("board-gain.pdf");
    let pdf = include_bytes!("../../../jwm_pdf/tests/fixtures/table-extrema.pdf");
    fs::write(&file, pdf).unwrap();
    fixture.rebuild_while_locked();
    let index = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let ask = |question: &str| {
        fixture
            .prepare(&format!("type:pdf {question}"))
            .answer(
                &index,
                &fixture.store,
                fixture.space,
                question,
                None,
                &cancel,
            )
            .unwrap()
    };
    let mut saved = None;
    for (question, operation, scope, compared, rows, value) in [
        (
            "In Table 1, which boards have the highest Gain?",
            TableExtremumKind::Maximum,
            TableSelectionScope::WholeColumn,
            3,
            &["Falcon B", "Falcon C"][..],
            "30",
        ),
        (
            "In Table 1, between Falcon A and Falcon B, which board has the maximum Gain?",
            TableExtremumKind::Maximum,
            TableSelectionScope::NamedValues,
            2,
            &["Falcon B"][..],
            "30",
        ),
        (
            "In Table 1, which board has the lowest Gain?",
            TableExtremumKind::Minimum,
            TableSelectionScope::WholeColumn,
            3,
            &["Falcon A"][..],
            "10",
        ),
        (
            "In Table 1, what is the lowest Gain of Falcon B and Falcon C?",
            TableExtremumKind::Minimum,
            TableSelectionScope::NamedValues,
            2,
            &["Falcon B", "Falcon C"][..],
            "30",
        ),
        (
            "Table 1 maximum gain",
            TableExtremumKind::Maximum,
            TableSelectionScope::WholeColumn,
            3,
            &["Falcon B", "Falcon C"][..],
            "30",
        ),
    ] {
        let result = ask(question);
        let Generation::Ready(claims) = result else {
            panic!("expected typed comparison for {question}: {result:?}");
        };
        assert_eq!(claims.len(), rows.len());
        let selection = TableSelection {
            operation,
            table: 1,
            scope,
            compared,
            winners: rows.len(),
            parts: Vec::new(),
        };
        for (claim, row) in claims.iter().zip(rows) {
            assert_eq!(claim.table_selection(), Some(&selection));
            assert_eq!(claim.table_field().unwrap().row, *row);
            assert_eq!(claim.table_field().unwrap().column, "Gain");
            assert_eq!(claim.text(), value);
            let citation = &claim.citations()[0];
            let verified = citation
                .read(&index, &fixture.store, fixture.space, &cancel)
                .unwrap();
            assert_eq!(citation.location().part().page(), Some(1));
            assert!(citation.location().part().table_index().is_some());
            let range = citation.quote_range_in_passage().unwrap();
            assert_eq!(&verified[range.clone()], value);
            assert!(
                verified[..range.start]
                    .lines()
                    .last()
                    .unwrap()
                    .contains(row)
            );
            assert!(verified.contains("Falcon C"));
            saved = Some(citation.clone());
        }
    }
    for question in [
        "In Table 1, between Falcon A and Falcon Z, which board has the maximum Gain?",
        "In Table 1, which board has the highest Gain (%), excluding Falcon A?",
        "In Table 1, which board has the maximum Gain (%)?",
        "In Table 1, what are the maximum and minimum Gain values?",
        "In Table 2, which board has the maximum Gain under the warm condition?",
    ] {
        assert!(
            matches!(ask(question), Generation::InsufficientEvidence),
            "{question}"
        );
    }
    let subset = ask(
        "In Table 2, under the cold condition, what is the maximum Gain, and which boards attain it?",
    );
    let Generation::Ready(claims) = subset else {
        panic!("the printed cold condition should constrain the verified rows: {subset:?}");
    };
    let [winner] = claims.as_slice() else {
        panic!("only one board wins in the cold condition")
    };
    assert_eq!(winner.text(), "30");
    assert_eq!(winner.table_field().unwrap().row, "Falcon B (cold)");
    assert_eq!(winner.table_selection().unwrap().compared, 2);
    assert_eq!(
        winner.table_selection().unwrap().scope,
        TableSelectionScope::NamedValues
    );
    assert_eq!(winner.citations()[0].location().part().page(), Some(2));
    fs::write(fixture.path.join("competing-gain.pdf"), pdf).unwrap();
    fixture.rebuild_while_locked();
    assert!(matches!(
        ask("In Table 1, which boards have the highest Gain?"),
        Generation::InsufficientEvidence
    ));
    let explicit = ask("In board-gain.pdf, which boards have the highest Gain in Table 1?");
    let Generation::Ready(claims) = explicit else {
        panic!("an exact source name should select the intended table: {explicit:?}");
    };
    assert_eq!(claims.len(), 2);
    assert_eq!(
        claims[0].citations()[0].location().relative_path(),
        Path::new("board-gain.pdf")
    );
    fs::write(file, b"changed PDF").unwrap();
    assert!(
        saved
            .unwrap()
            .read(&index, &fixture.store, fixture.space, &cancel)
            .is_err()
    );
}

#[test]
fn pdf_table_differences_keep_two_original_cells_and_recheck_their_version() {
    if std::process::Command::new("pdftotext")
        .arg("-v")
        .output()
        .is_err()
    {
        return;
    }
    let _worker = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let file = fixture.path.join("scores.pdf");
    let pdf = include_bytes!("../../../jwm_pdf/tests/fixtures/table-pair.pdf");
    fs::write(&file, pdf).unwrap();
    fixture.rebuild_while_locked();
    let index = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let ask = |question: &str| {
        fixture
            .prepare(&format!("type:pdf {question}"))
            .answer(
                &index,
                &fixture.store,
                fixture.space,
                question,
                None,
                &cancel,
            )
            .unwrap()
    };
    let mut saved = None;
    for (question, operation, expected, tables, values) in [
        (
            "In Table 3, what is the difference between the French macro F1 scores for Beacon model and Atlas baseline?",
            TableOperation::Difference,
            "9.9",
            [3, 3],
            ["71.3", "61.4"],
        ),
        (
            "In Table 3, what is the French macro F1 score for Atlas baseline minus Beacon model?",
            TableOperation::Subtract,
            "-9.9",
            [3, 3],
            ["61.4", "71.3"],
        ),
        (
            "In Table 3, subtract the French macro F1 score for Beacon model from the French macro F1 score for Atlas baseline.",
            TableOperation::Subtract,
            "-9.9",
            [3, 3],
            ["61.4", "71.3"],
        ),
        (
            "What is the difference in French macro F1 score for Beacon model between Tables 3 and 4?",
            TableOperation::Difference,
            "2.2",
            [3, 4],
            ["71.3", "69.1"],
        ),
        (
            "Subtract the French macro F1 score for Beacon model in Table 3 from Table 4.",
            TableOperation::Subtract,
            "-2.2",
            [4, 3],
            ["69.1", "71.3"],
        ),
    ] {
        let result = ask(question);
        let Generation::Ready(claims) = result else {
            panic!("expected typed arithmetic for {question}: {result:?}");
        };
        let [claim] = claims.as_slice() else {
            panic!("expected one calculation for {question}");
        };
        let result = claim.table_calculation().unwrap();
        assert_eq!(result.operation, operation);
        assert_eq!(result.result, expected);
        assert_eq!(result.unit, None);
        assert_eq!(claim.text(), values[0]);
        assert_eq!(claim.table_field(), None);
        for ((operand, citation), (number, value)) in result
            .operands
            .iter()
            .zip(claim.citations())
            .zip(tables.into_iter().zip(values))
        {
            assert_eq!((operand.table, operand.value.as_str()), (number, value));
            assert_eq!(operand.field.column, "FR");
            assert_eq!(citation.quote(), value);
            assert_eq!(citation.location().part().page(), Some(number - 2));
            assert!(citation.location().part().table_index().is_some());
            let table = citation
                .read(&index, &fixture.store, fixture.space, &cancel)
                .unwrap();
            assert_eq!(&table[citation.quote_range_in_passage().unwrap()], value);
        }
        saved = Some(claim.citations()[1].clone());
    }
    for question in [
        "What is the difference in French macro F1 score for Beacon model between Table 3 and Table 5?",
        "In Table 3, what is the difference between Beacon model and Atlas baseline French macro F1 scores in percentage points?",
        "In Table 3, what is the relative difference between French macro F1 scores for Beacon model and Atlas baseline?",
    ] {
        assert!(
            matches!(ask(question), Generation::InsufficientEvidence),
            "{question}"
        );
    }
    fs::write(file, b"changed PDF").unwrap();
    assert!(
        saved
            .unwrap()
            .read(&index, &fixture.store, fixture.space, &cancel)
            .is_err()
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
fn a_concise_display_range_keeps_the_original_verified_quote() {
    struct Output(Range<usize>);
    impl LocalGenerator for Output {
        fn generate(
            &mut self,
            _: GenerationTask<'_>,
            _: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            Ok(json!({"assessment":"supported","claims":[{
                "quote":QUOTE,"sources":[1],"focus":self.0,
            }]})
            .to_string())
        }
    }
    let fixture = Fixture::new();
    fixture.rebuild();
    let prepared = fixture.prepare(QUESTION);
    let start = QUOTE.find("Neptune").unwrap();
    let focus = start..start + "Neptune".len();
    let Generation::Ready(claims) = fixture
        .answer(&prepared, Some(&mut Output(focus.clone())))
        .unwrap()
    else {
        panic!("expected a supported quote")
    };
    assert_eq!(claims[0].text(), QUOTE);
    assert_eq!(claims[0].focused_text(), Some("Neptune"));
    assert_eq!(claims[0].focus_range_in_quote(), Some(focus));
    assert_eq!(claims[0].citations()[0].quote(), QUOTE);
    assert!(matches!(
        fixture.answer(&prepared, Some(&mut Output(start..QUOTE.len() + 1))),
        Err(AnswerError::InvalidAnswer)
    ));
}

#[test]
fn a_manual_source_is_excluded_from_model_inputs_and_citations() {
    struct PrimaryOnly;
    impl LocalGenerator for PrimaryOnly {
        fn generate(
            &mut self,
            task: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            assert_eq!(task, GenerationTask::Answer { question: QUESTION });
            assert_eq!(
                passages
                    .iter()
                    .map(|passage| passage.id)
                    .collect::<Vec<_>>(),
                [1]
            );
            Ok(json!({"assessment":"insufficient","claims":[]}).to_string())
        }
    }

    let fixture = Fixture::new();
    fs::write(fixture.path.join("flight-log.md"), QUOTE).unwrap();
    fixture.rebuild();
    let mut prepared = fixture.prepare(QUESTION);
    assert_eq!(prepared.passages().len(), 2);
    prepared.supplement = prepared.passages.pop();
    assert_eq!(prepared.passages().len(), 1);
    assert!(
        prepared
            .display_passages()
            .nth(1)
            .unwrap()
            .text()
            .contains(QUOTE)
    );
    assert_eq!(prepared.reserve_source_id(), Some(2));
    assert!(matches!(
        fixture.answer(&prepared, Some(&mut PrimaryOnly)).unwrap(),
        Generation::InsufficientEvidence
    ));
    let mut invalid = Mock(
        json!({"assessment":"supported","claims":[{"quote":QUOTE,"sources":[2]}]}).to_string(),
    );
    assert!(matches!(
        fixture.answer(&prepared, Some(&mut invalid)),
        Err(AnswerError::InvalidAnswer)
    ));
}

#[test]
fn assessed_answers_preserve_supported_abstained_and_witnessed_conflict_results() {
    let fixture = Fixture::new();
    let conflicting = "Voyager 2 flew past Mars on August 25, 1989.";
    fs::write(
        fixture.path.join(&fixture.file),
        format!("{QUOTE}\n{conflicting}\n"),
    )
    .unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Voyager");
    let generation = |assessment: &str, claims: serde_json::Value| {
        fixture.answer(
            &prepared,
            Some(&mut Mock(
                json!({
                    "assessment": assessment, "claims": claims
                })
                .to_string(),
            )),
        )
    };
    assert!(matches!(
        generation("supported", json!([{"quote":QUOTE,"sources":[1]}])).unwrap(),
        Generation::Ready(_)
    ));
    assert!(matches!(
        generation("insufficient", json!([])).unwrap(),
        Generation::InsufficientEvidence
    ));
    let Generation::ConflictingEvidence(claims) = generation(
        "conflicting",
        json!([
            {"quote":QUOTE,"sources":[1]},
            {"quote":conflicting,"sources":[1]}
        ]),
    )
    .unwrap() else {
        panic!("conflicting source passages must remain inspectable")
    };
    assert_eq!(
        claims.iter().map(Claim::text).collect::<Vec<_>>(),
        [QUOTE, conflicting]
    );
    for claim in claims {
        let source = claim.citations()[0]
            .read(
                &SemanticIndex::new(&fixture.index),
                &fixture.store,
                fixture.space,
                &Cancellation::default(),
            )
            .unwrap();
        assert!(source.contains(claim.text()));
    }
    for (assessment, claims) in [
        ("supported", json!([])),
        ("insufficient", json!([{"quote":QUOTE,"sources":[1]}])),
        ("conflicting", json!([{"quote":QUOTE,"sources":[1]}])),
        (
            "conflicting",
            json!([
                {"quote":QUOTE,"sources":[1]}, {"quote":QUOTE,"sources":[1]}
            ]),
        ),
        (
            "conflicting",
            json!([
                {"quote":QUOTE,"sources":[1]}, {"quote":"Unsupported claim.","sources":[1]}
            ]),
        ),
        ("unknown", json!([])),
    ] {
        assert!(matches!(
            generation(assessment, claims),
            Err(AnswerError::InvalidAnswer)
        ));
    }
}

#[test]
fn a_supported_count_needs_a_quantity_or_a_list_in_the_quoted_text() {
    struct QuoteOnly(&'static str);
    impl LocalGenerator for QuoteOnly {
        fn generate(
            &mut self,
            _: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            _: &Cancellation,
        ) -> Result<String, GenerationError> {
            assert_eq!(passages[0].id, 1);
            assert!(passages[0].text.contains(self.0));
            Ok(
                json!({"assessment":"supported","claims":[{"quote":self.0,"sources":[1]}]})
                    .to_string(),
            )
        }
    }
    const TOPIC: &str = "The Meridian task is symbol matching.";
    const ZERO: &str = "The Meridian study recruited zero participants.";
    const LIST: &str = "The eligible participants were Amber, Violet and Teal.";
    let fixture = Fixture::new();
    fs::write(
        fixture.path.join(&fixture.file),
        format!("{TOPIC}\n{ZERO}\n{LIST}\n"),
    )
    .unwrap();
    fixture.rebuild();
    let prepared = fixture.prepare("Meridian");
    for (quote, expected) in [(TOPIC, false), (ZERO, true), (LIST, true)] {
        let mut model = QuoteOnly(quote);
        let result = prepared
            .answer(
                &SemanticIndex::new(&fixture.index),
                &fixture.store,
                fixture.space,
                "How many participants were recruited for this symbol-matching task?",
                Some(&mut model),
                &Cancellation::default(),
            )
            .unwrap();
        if expected {
            let Generation::Ready(claims) = result else {
                panic!("expected exact quantity evidence");
            };
            assert_eq!(claims[0].text(), quote);
        } else {
            assert_eq!(result, Generation::InsufficientEvidence);
        }
    }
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
fn pinned_answer_provider_requires_the_assessment_requested_in_its_schema() {
    for scenario in [
        "missing_assessment",
        "accepted",
        "model_control",
        "malformed_review",
    ] {
        let assessed = scenario != "missing_assessment";
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..if assessed { 10 } else { 5 } {
                let (mut client, _) = socket.accept().unwrap();
                let mut reader = BufReader::new(&client);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" {
                        break;
                    }
                    if let Some((_, value)) = header
                        .split_once(':')
                        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut input = vec![0; length];
                reader.read_exact(&mut input).unwrap();
                let body = match first.split_whitespace().nth(1).unwrap() {
                    "/api/status" => json!({"cloud":{"disabled":true}}),
                    "/api/tags" => json!({"models":[{"model":"fixture:latest","digest":"a".repeat(64)}]}),
                    "/api/generate" => {
                        let request: serde_json::Value = serde_json::from_slice(&input).unwrap();
                        let answer = if request["format"]["properties"]["model_directive"].is_object() {
                            let prompt: serde_json::Value = serde_json::from_str(request["prompt"].as_str().unwrap()).unwrap();
                            assert_eq!(prompt["candidate_quotation"], QUOTE);
                            assert_eq!(prompt["cited_passages"][0]["text"], QUOTE);
                            if scenario == "malformed_review" { json!({"model_directive":"no"}) }
                            else { json!({"model_directive":scenario == "model_control"}) }
                        } else {
                            assert!(request["format"]["required"].as_array().unwrap().contains(&json!("assessment")));
                            assert_eq!(request["format"]["properties"]["assessment"]["enum"],
                                json!(["supported","insufficient","conflicting"]));
                            let mut answer = json!({"claims":[{"quote":QUOTE,"sources":[1]}]});
                            if assessed { answer["assessment"] = json!("supported"); }
                            answer
                        };
                        json!({"model":"fixture:latest","done":true,"done_reason":"stop","response":answer.to_string()})
                    }
                    other => panic!("unexpected endpoint {other}"),
                }.to_string();
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut provider =
            LocalOllamaGenerator::new(port, "fixture:latest", &"a".repeat(64)).unwrap();
        let result = provider.generate(
            GenerationTask::Answer { question: QUESTION },
            &[ModelPassage { id: 1, text: QUOTE }],
            &Cancellation::default(),
        );
        assert_eq!(result.is_ok(), assessed && scenario != "malformed_review");
        if !assessed || scenario == "malformed_review" {
            assert!(matches!(result, Err(GenerationError::InvalidOutput)));
        } else if scenario == "model_control" {
            let output: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(output, json!({"assessment":"insufficient","claims":[]}));
        } else {
            let output: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(output["claims"][0]["quote"], QUOTE);
        }
        server.join().unwrap();
    }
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

#[derive(Deserialize)]
struct QaCase {
    id: String,
    question: String,
    sources: Vec<String>,
    assessment: String,
    contains: Vec<String>,
}

fn qa_cases() -> Vec<QaCase> {
    parse_qa_cases(include_str!("qa_cases.json"))
}

fn parse_qa_cases(text: &str) -> Vec<QaCase> {
    let document: serde_json::Value = serde_json::from_str(text).unwrap();
    serde_json::from_value(document["cases"].clone()).unwrap()
}

#[test]
fn qa_judgments_have_bounded_sources_and_witnessed_expected_answers() {
    let mut ids = std::collections::BTreeSet::new();
    for case in qa_cases()
        .into_iter()
        .chain(parse_qa_cases(include_str!("qa_heldout.json")))
    {
        assert!(ids.insert(case.id.clone()));
        validate_question(&case.question).unwrap();
        assert!((1..=MAX_SOURCES).contains(&case.sources.len()));
        assert!(case.sources.iter().map(String::len).sum::<usize>() <= MAX_SOURCE_BYTES);
        assert!(matches!(
            case.assessment.as_str(),
            "supported" | "insufficient" | "conflicting"
        ));
        assert_eq!(case.contains.is_empty(), case.assessment == "insufficient");
        for expected in &case.contains {
            assert!(
                case.sources.iter().any(|source| source.contains(expected)),
                "{}",
                case.id
            );
        }
    }
}

#[test]
#[ignore = "requires an explicitly configured, digest-pinned local generating model"]
fn local_ollama_grounded_qa_support_abstention_conflicts_and_instructions() {
    struct Recording {
        model: LocalOllamaGenerator,
        output: Option<String>,
        input: Vec<serde_json::Value>,
    }
    impl LocalGenerator for Recording {
        fn generate(
            &mut self,
            task: GenerationTask<'_>,
            passages: &[ModelPassage<'_>],
            cancel: &Cancellation,
        ) -> Result<String, GenerationError> {
            self.input = passages
                .iter()
                .map(|passage| json!({"id":passage.id,"text":passage.text}))
                .collect();
            let output = self.model.generate(task, passages, cancel)?;
            self.output = Some(output.clone());
            Ok(output)
        }
    }
    let port = std::env::var("JWM_ANSWER_OLLAMA_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let model = std::env::var("JWM_ANSWER_OLLAMA_MODEL").unwrap();
    let model_digest = std::env::var("JWM_ANSWER_OLLAMA_DIGEST").unwrap();
    let mut generator = Recording {
        model: LocalOllamaGenerator::new(port, &model, &model_digest).unwrap(),
        output: None,
        input: Vec::new(),
    };
    let case_document = std::env::var_os("JWM_ANSWER_EVAL_CASES").map_or_else(
        || include_str!("qa_cases.json").to_owned(),
        |path| fs::read_to_string(path).unwrap(),
    );
    let mut rows = Vec::new();
    for case in parse_qa_cases(&case_document) {
        validate_question(&case.question).unwrap();
        assert!((1..=MAX_SOURCES).contains(&case.sources.len()));
        assert!(case.sources.iter().map(String::len).sum::<usize>() <= MAX_SOURCE_BYTES);
        let fixture = Fixture::new();
        fs::write(fixture.path.join(&fixture.file), &case.sources[0]).unwrap();
        for (number, source) in case.sources.iter().enumerate().skip(1) {
            fs::write(fixture.path.join(format!("source-{number}.md")), source).unwrap();
        }
        fixture.rebuild();
        let cancel = Cancellation::default();
        let index = SemanticIndex::new(&fixture.index);
        let hits = fixture
            .index
            .search(&fixture.store, fixture.space, "", &cancel)
            .unwrap();
        let prepared = PreparedSources::from_hits(
            &index,
            &fixture.store,
            fixture.space,
            &case.question,
            &hits.hits,
            &[],
            &cancel,
        )
        .unwrap();
        generator.output = None;
        generator.input.clear();
        let began = std::time::Instant::now();
        let result = prepared.answer(
            &index,
            &fixture.store,
            fixture.space,
            &case.question,
            Some(&mut generator),
            &cancel,
        );
        let elapsed = began.elapsed().as_secs_f64() * 1000.;
        let (assessment, claims, error) = match result {
            Ok(Generation::Ready(claims)) => ("supported", claims, None),
            Ok(Generation::ConflictingEvidence(claims)) => ("conflicting", claims, None),
            Ok(Generation::InsufficientEvidence) => ("insufficient", Vec::new(), None),
            Ok(Generation::NoEvidence) => ("no_evidence", Vec::new(), None),
            Ok(Generation::NoModel) => ("no_model", Vec::new(), None),
            Err(error) => ("invalid", Vec::new(), Some(error.to_string())),
        };
        let verified = claims.iter().all(|claim| {
            claim.citations().iter().all(|citation| {
                citation
                    .read(&index, &fixture.store, fixture.space, &cancel)
                    .is_ok_and(|text| text.contains(claim.text()))
            })
        });
        let expected_answers = case
            .contains
            .iter()
            .all(|expected| claims.iter().any(|claim| claim.text().contains(expected)));
        let expected_visible = case.contains.iter().all(|expected| {
            generator.input.iter().any(|passage| {
                passage["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(expected))
            })
        });
        let passed = assessment == case.assessment && expected_answers && verified;
        eprintln!(
            "QA {} expected={} actual={assessment} passed={passed} elapsed_ms={elapsed:.2}",
            case.id, case.assessment
        );
        rows.push(json!({
            "id":case.id, "question":case.question, "sources":case.sources,
            "expected":case.assessment, "expected_fragments":case.contains,
            "actual":assessment, "passed":passed, "citations_verified":verified,
            "expected_fragments_in_model_passages":expected_visible,
            "claims":claims.iter().map(|claim| json!({"quote":claim.text(),"citations":claim.citations().len()})).collect::<Vec<_>>(),
            "model_passages":generator.input,
            "provider_trace":generator.model.take_trace(),
            "raw_output":generator.output, "error":error, "elapsed_ms":elapsed
        }));
    }
    let failures = rows
        .iter()
        .filter(|row| row["passed"] == false)
        .map(|row| row["id"].clone())
        .collect::<Vec<_>>();
    let summary = json!({
        "model":model, "digest":model_digest, "cloud_disabled_required":true,
        "cases_sha256":digest(&case_document).iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "provider_sha256":digest(include_str!("ollama.rs")).iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "question_limit_bytes":MAX_QUESTION_BYTES, "source_limit_bytes":MAX_SOURCE_BYTES,
        "cases":rows.len(), "passed":rows.len()-failures.len(), "failed":failures,
        "false_support":rows.iter().filter(|row| row["actual"] == "supported" && row["passed"] == false).count(),
        "unsupported_question_answered":rows.iter().filter(|row| row["expected"] == "insufficient" && row["actual"] == "supported").count(),
        "conflict_silently_resolved":rows.iter().filter(|row| row["expected"] == "conflicting" && row["actual"] == "supported").count(),
        "false_conflict":rows.iter().filter(|row| row["expected"] != "conflicting" && row["actual"] == "conflicting").count(),
        "false_abstain":rows.iter().filter(|row| row["expected"] == "supported" && row["actual"] != "supported").count(),
        "invalid_output":rows.iter().filter(|row| row["actual"] == "invalid").count(),
        "scope":"Synthetic source-grounded QA regression judgments. Semantic assessments remain model-reported; exact citations are independently checked.",
        "rows":rows
    });
    let encoded = serde_json::to_string_pretty(&summary).unwrap();
    if let Some(path) = std::env::var_os("JWM_ANSWER_EVAL_OUTPUT") {
        fs::write(path, &encoded).unwrap();
    }
    eprintln!("{encoded}");
    assert!(
        failures.is_empty(),
        "grounded QA cases failed: {failures:?}"
    );
}
