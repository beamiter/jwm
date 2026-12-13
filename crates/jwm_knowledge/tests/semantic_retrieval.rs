#![cfg(all(target_os = "linux", feature = "semantic-index"))]

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    markdown,
    semantic_index::{
        EmbeddingError, EmbeddingInput, EmbeddingModel, EmbeddingProvider, HybridRequest,
        HybridSearch, LocalOllama, SemanticIndex, SemanticStatus,
    },
    store::{Root, SpaceId, Store},
    text_index::{TextIndex, TextIndexError},
    text_workspace::attach_root,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
};

static INDEX_TEST: Mutex<()> = Mutex::new(());

struct Fixture {
    directory: PathBuf,
    profile: Store,
    space: SpaceId,
    root: Root,
    index: TextIndex,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("jwm-semantic-test-{}", markdown::new_id().unwrap()));
        let path = directory.join("authorized");
        fs::create_dir_all(&path).unwrap();
        let mut profile = Store::at(&directory.join("profile")).unwrap();
        let space = profile.create_space("Research").unwrap();
        attach_root(&mut profile, space, &path).unwrap();
        let root = profile.roots(space).unwrap().pop().unwrap();
        let index = TextIndex::at(&directory.join("index")).unwrap();
        Self {
            directory,
            profile,
            space,
            root,
            index,
        }
    }

    fn put(&self, name: &str, body: &str) {
        fs::write(self.root.path.join(name), body).unwrap();
    }

    fn search(&self, query: &str, provider: Option<&mut dyn EmbeddingProvider>) -> HybridSearch {
        SemanticIndex::new(&self.index)
            .search(
                &self.profile,
                self.space,
                HybridRequest {
                    query,
                    roots: std::slice::from_ref(&self.root),
                    limit: 6,
                    provider,
                },
                &Cancellation::default(),
            )
            .unwrap()
    }

    fn index(&self) {
        self.index
            .rebuild(
                &self.profile,
                self.space,
                &self.root,
                &Cancellation::default(),
            )
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct TestProvider {
    revision: &'static str,
    passages: usize,
    fail: bool,
}

impl EmbeddingProvider for TestProvider {
    fn model(&self) -> EmbeddingModel {
        EmbeddingModel::new("Test double", self.revision, 2).unwrap()
    }

    fn embed(
        &mut self,
        kind: EmbeddingInput,
        inputs: &[&str],
        _: &Cancellation,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        if self.fail {
            return Err(EmbeddingError::Unavailable("offline fixture"));
        }
        if kind == EmbeddingInput::Passage {
            self.passages += inputs.len();
        }
        Ok(inputs
            .iter()
            .map(|text| {
                if text.contains("机制") {
                    vec![1., 0.]
                } else {
                    vec![0., 1.]
                }
            })
            .collect())
    }
}

#[test]
fn hybrid_can_find_and_verify_evidence_at_the_end_of_a_long_source() {
    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let ending = "这个机制在停机时保存进度。";
    let filler: String = (0..8000)
        .map(|day| format!("Day {day}: Routine notes about the weather and the bus schedule.\n"))
        .collect();
    let text = format!("# Operations journal\n{filler}\n{ending}\n");
    assert!(text.len() > 128 * 1024);
    fixture.put("a.md", "A short archived note on weather patterns.");
    fixture.put("z.md", &text);
    fixture.index();

    let mut provider = TestProvider {
        revision: "long-source-v1",
        passages: 0,
        fail: false,
    };
    // The fake model connects the query's shared category marker with the
    // source, while literal search requires the whole source-absent phrase.
    let query = "完整机制";
    assert!(fixture.search(query, None).page.search.hits.is_empty());
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let coverage = semantic
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert!(coverage.partial);
    assert_eq!(coverage.chunks, 129);
    assert_eq!(provider.passages, coverage.chunks);
    let unchanged = semantic
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert_eq!(unchanged, coverage);
    assert_eq!(
        provider.passages, coverage.chunks,
        "reuse partial coverage by exact range"
    );

    let mixed = fixture.search(query, Some(&mut provider));
    let evidence = mixed.evidence.first().unwrap();
    assert_eq!(evidence.hit().relative_path(), Path::new("z.md"));
    let range = evidence.part().byte_range();
    assert!(range.start > 128 * 1024);
    let (locator, original) = semantic
        .locate_evidence(&fixture.profile, fixture.space, evidence, &cancel)
        .unwrap();
    assert!(original.ends_with(ending));
    assert_eq!(&text[range], original);
    fs::write(
        fixture.root.path.join("z.md"),
        format!("{text}\nNew revision"),
    )
    .unwrap();
    assert!(
        semantic
            .read_located_evidence(&fixture.profile, fixture.space, &locator, &cancel)
            .is_err()
    );
}

#[test]
fn hybrid_requires_quoted_phrases_before_selecting_dense_candidates() {
    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    for id in 0..220 {
        fixture.put(
            &format!("a-{id:03}.md"),
            "The epoch is ready, and the 机制 recovers by starting a different workflow.",
        );
    }
    fixture.put("z.md", "The 机制 reports epoch ready once it recovers.");
    fixture.index();
    let mut provider = TestProvider {
        revision: "exact-phrases-v1",
        passages: 0,
        fail: false,
    };
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    semantic
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &cancel,
        )
        .unwrap();
    for query in [
        "How does the 机制 recover after \"epoch ready\"?",
        "\"epoch ready\"",
    ] {
        let mixed = fixture.search(query, Some(&mut provider));
        assert!(matches!(mixed.status, SemanticStatus::Ready(_)));
        assert_eq!(mixed.page.search.hits.len(), 1);
        assert_eq!(mixed.evidence.len(), 1);
        let evidence = &mixed.evidence[0];
        assert_eq!(evidence.hit().relative_path(), Path::new("z.md"));
        assert!(
            semantic
                .read_evidence(&fixture.profile, fixture.space, evidence, &cancel)
                .unwrap()
                .contains("epoch ready")
        );
    }
}

#[test]
fn explicit_semantic_cache_reuses_versions_and_falls_back_to_lexical() {
    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    fixture.put(
        "a.md",
        "  # Direct lexical term\n\nSome introductory text.   \n",
    );
    let exact = "完整的机制采用写前日志。";
    fixture.put("b.md", &format!("\n\t  {exact}  \n"));
    let blocked = fixture.directory.join("outside");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("outside.md"), exact).unwrap();
    std::os::unix::fs::symlink(
        blocked.join("outside.md"),
        fixture.root.path.join("alias.md"),
    )
    .unwrap();
    fixture.index();

    let lexical = fixture.search("lexical term", None);
    assert_eq!(lexical.status, SemanticStatus::Disabled);
    assert_eq!(
        lexical.page.search.hits[0].relative_path(),
        Path::new("a.md")
    );
    assert!(!fixture.directory.join("index/semantic-v1").exists());

    let mut provider = TestProvider {
        revision: "test-v1",
        passages: 0,
        fail: false,
    };
    assert_eq!(
        fixture.search("机制", Some(&mut provider)).status,
        SemanticStatus::NeedsIndex
    );
    let index = SemanticIndex::new(&fixture.index);
    let rebuild = |provider: &mut TestProvider| {
        index.rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            provider,
            &Cancellation::default(),
        )
    };
    let coverage = rebuild(&mut provider).unwrap();
    assert_eq!(
        (
            coverage.indexed_roots,
            coverage.documents,
            coverage.chunks,
            coverage.partial
        ),
        (1, 2, 2, false)
    );
    assert_eq!(provider.passages, 2);

    let reopened_index = TextIndex::at(&fixture.directory.join("index")).unwrap();
    let reopened = SemanticIndex::new(&reopened_index);
    let result = reopened
        .search(
            &fixture.profile,
            fixture.space,
            HybridRequest {
                query: "机制",
                roots: std::slice::from_ref(&fixture.root),
                limit: 2,
                provider: Some(&mut provider),
            },
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(result.status, SemanticStatus::Ready(coverage));
    assert_eq!(
        result.page.search.hits[0].relative_path(),
        Path::new("b.md")
    );
    let evidence = &result.evidence[0];
    assert_eq!(
        reopened
            .read_evidence(
                &fixture.profile,
                fixture.space,
                evidence,
                &Cancellation::default()
            )
            .unwrap(),
        exact
    );

    let absolute = fixture.root.path.join("a.md");
    let exact_match = fixture.search(absolute.to_str().unwrap(), Some(&mut provider));
    assert_eq!(exact_match.page.search.hits[0].path(), absolute);

    provider.fail = true;
    let offline = fixture.search("lexical term", Some(&mut provider));
    assert_eq!(offline.status, SemanticStatus::Unavailable);
    assert_eq!(
        offline.page.search.hits[0].relative_path(),
        Path::new("a.md")
    );
    provider.fail = false;

    fixture.put("b.md", "Replacement body with a different version.");
    let changed = fixture.search("机制", Some(&mut provider));
    assert!(
        changed
            .page
            .search
            .hits
            .iter()
            .all(|hit| hit.relative_path() != Path::new("b.md"))
    );
    assert!(matches!(
        reopened.read_evidence(
            &fixture.profile,
            fixture.space,
            evidence,
            &Cancellation::default()
        ),
        Err(TextIndexError::HitExpired)
    ));
    fixture.index();
    let retained = fixture.search("机制", Some(&mut provider));
    assert!(matches!(retained.status, SemanticStatus::Retained { .. }));
    assert_eq!(retained.evidence.len(), 1);
    assert_eq!(
        retained.evidence[0].hit().relative_path(),
        Path::new("a.md")
    );
    rebuild(&mut provider).unwrap();
    assert_eq!(
        provider.passages, 3,
        "unchanged file version reused its vector"
    );

    provider.revision = "test-v2";
    assert_eq!(
        fixture.search("机制", Some(&mut provider)).status,
        SemanticStatus::NeedsIndex
    );
    provider.fail = true;
    assert!(rebuild(&mut provider).is_err());
    provider.fail = false;
    provider.revision = "test-v1";
    assert!(matches!(
        fixture.search("机制", Some(&mut provider)).status,
        SemanticStatus::Ready(_)
    ));
    fixture
        .profile
        .revoke_root(fixture.space, &fixture.root.path)
        .unwrap();
    assert!(matches!(
        index.search(
            &fixture.profile,
            fixture.space,
            HybridRequest {
                query: "机制",
                roots: std::slice::from_ref(&fixture.root),
                limit: 2,
                provider: Some(&mut provider),
            },
            &Cancellation::default()
        ),
        Err(TextIndexError::RootNotAuthorized)
    ));
}

#[test]
fn changed_semantic_candidates_cannot_evict_an_unchanged_source() {
    let _guard = INDEX_TEST.lock().unwrap();
    let mut fixture = Fixture::new();
    for number in 0..=2 * jwm_content_index::SEARCH_RESULT_LIMIT {
        fixture.put(&format!("a-{number:03}.md"), "Recovered state (机制)");
    }
    fixture.put(
        "z-retained.md",
        "Persistent history of acknowledged transactions.",
    );
    fixture.index();
    let mut provider = TestProvider {
        revision: "retained-top-level",
        passages: 0,
        fail: false,
    };
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    semantic
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert_eq!(
        fixture.search("机制", Some(&mut provider)).evidence[0]
            .hit()
            .relative_path(),
        Path::new("a-000.md")
    );

    for number in 0..=2 * jwm_content_index::SEARCH_RESULT_LIMIT {
        fixture.put(
            &format!("a-{number:03}.md"),
            "Current revision of an unrelated report.",
        );
    }
    fixture.put("new.md", "New material about a different 机制.");
    fixture.index();
    let retained = fixture.search("机制", Some(&mut provider));
    assert!(matches!(retained.status, SemanticStatus::Retained { .. }));
    assert!(
        retained
            .page
            .search
            .hits
            .iter()
            .any(|hit| hit.relative_path() == Path::new("new.md"))
    );
    assert_eq!(retained.evidence.len(), 1);
    let evidence = &retained.evidence[0];
    assert_eq!(evidence.hit().relative_path(), Path::new("z-retained.md"));
    assert_eq!(
        semantic
            .read_evidence(&fixture.profile, fixture.space, evidence, &cancel)
            .unwrap(),
        "Persistent history of acknowledged transactions."
    );

    fixture
        .profile
        .revoke_root(fixture.space, &fixture.root.path)
        .unwrap();
    attach_root(&mut fixture.profile, fixture.space, &fixture.root.path).unwrap();
    fixture.root = fixture.profile.roots(fixture.space).unwrap().pop().unwrap();
    let reattached = fixture.search("机制", Some(&mut provider));
    assert_eq!(reattached.status, SemanticStatus::NeedsIndex);
    assert!(reattached.evidence.is_empty());
}

#[test]
fn cloud_capable_server_never_receives_text() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let local = thread::spawn(move || {
        let (mut client, _) = server.accept().unwrap();
        let mut reader = BufReader::new(&mut client);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "GET /api/status HTTP/1.1");
        while !line.trim_end().is_empty() {
            line.clear();
            reader.read_line(&mut line).unwrap();
        }
        let body = r#"{"cloud":{"disabled":false}}"#;
        write!(
            client,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        server.set_nonblocking(true).unwrap();
        server
    });
    let mut model = LocalOllama::new(port);
    assert!(matches!(
        model.embed(
            EmbeddingInput::Passage,
            &["private passage"],
            &Cancellation::default()
        ),
        Err(EmbeddingError::Unavailable(_))
    ));
    assert_eq!(
        local.join().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "requires the digest-pinned Qwen model on a cloud-disabled local Ollama server"]
fn qwen_retrieves_multilingual_research_paraphrases_with_verified_passages() {
    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let mut provider = LocalOllama::new(
        std::env::var("JWM_SEMANTIC_EVAL_PORT")
            .ok()
            .and_then(|port| port.parse().ok())
            .unwrap_or(11434),
    );
    for (name, body) in [
        (
            "recovery.md",
            "# Database durability\nAn append-only write-ahead log is flushed to stable storage before acknowledging a transaction. The database replays committed log records after an abrupt shutdown. Uncommitted work is rolled back.",
        ),
        (
            "geometry.md",
            "# 分离轴定理\n把两个凸多面体沿各候选方向投影。如果任一方向上的投影区间没有重叠，就能确定两者不发生碰撞。候选轴包括面法线和边向量叉积。",
        ),
        (
            "throttle.md",
            "# Token bucket\nA bucket accumulates permits at a steady cadence up to a fixed capacity. A client spends a permit for each operation. Spare permits let clients briefly exceed the average rate without violating the long-term quota.",
        ),
        (
            "display.md",
            "# 高分辨率显示\n先获取窗口所在输出设备的缩放系数。通过用屏幕像素坐标除以该系数，可以得到工具包用来布局界面的逻辑坐标。",
        ),
        (
            "consensus.md",
            "# Distributed membership\nA majority of participants elects a coordinator for a numbered term. A node with an outdated term steps down immediately. Joint consensus protects configuration transitions.",
        ),
        (
            "physics.md",
            "# 热交换\n热量通过流体运动、热辐射和固体传导从高温区域转移至低温区域。换热器的性能由面积、温差和传热系数决定。",
        ),
        (
            "archive.md",
            "# Archive rotation\nThe operator periodically copies closed image archives to removable storage. A weekly manifest records content hashes. The system can detect corruption by recomputing each hash.",
        ),
        (
            "assembly.md",
            "# 维护零件\n在拆解工具前，先按照维修手册释放机械压力。每个轴承的外壳上应标注生产批次，装配时对照规格表检查公差。",
        ),
    ] {
        fixture.put(name, body);
    }
    fs::write(
        fixture.root.path.join("layout.pdf"),
        include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    fixture.index();
    let index = SemanticIndex::new(&fixture.index);
    let coverage = index
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(coverage.embedded_documents, 9);
    let queries = [
        (
            "How do we keep recent writes after the machine unexpectedly loses power?",
            "recovery.md",
        ),
        ("怎样判断两个立体物件有没有相交？", "geometry.md"),
        (
            "How to admit short traffic spikes while limiting the sustained volume?",
            "throttle.md",
        ),
        (
            "限定客户端长期访问频率，同时放行短时间的流量峰值。",
            "throttle.md",
        ),
        (
            "How can I translate physical pixel positions to device-independent units?",
            "display.md",
        ),
        (
            "程序意外掉电后，怎样保证刚确认的修改没有丢失？",
            "recovery.md",
        ),
        ("节点换届时如何选出新的领导者？", "consensus.md"),
        (
            "How does energy move between warmer and cooler regions?",
            "physics.md",
        ),
    ];
    let mut baseline = 0;
    let mut reciprocal = 0.;
    let mut recall_three = 0;
    for (query, expected) in queries {
        let plain = fixture.search(query, None);
        let expected = Path::new(expected);
        baseline += usize::from(
            plain
                .page
                .search
                .hits
                .iter()
                .take(3)
                .any(|hit| hit.relative_path() == expected),
        );
        let mixed = fixture.search(query, Some(&mut provider));
        assert!(matches!(mixed.status, SemanticStatus::Ready(_)));
        let rank = mixed
            .page
            .search
            .hits
            .iter()
            .position(|hit| hit.relative_path() == expected)
            .map(|rank| rank + 1);
        println!("{query:?} => {expected:?} rank={rank:?}");
        reciprocal += rank.map_or(0., |rank| 1. / f64::from(rank as u32));
        recall_three += usize::from(rank.is_some_and(|rank| rank <= 3));
        let evidence = mixed
            .evidence
            .iter()
            .find(|evidence| evidence.hit().relative_path() == expected)
            .unwrap();
        let quote = index
            .read_evidence(
                &fixture.profile,
                fixture.space,
                evidence,
                &Cancellation::default(),
            )
            .unwrap();
        assert!(
            fs::read_to_string(evidence.hit().path())
                .unwrap()
                .contains(&quote)
        );
    }
    let pdf = fixture.search("rotated evidence", Some(&mut provider));
    let evidence = pdf
        .evidence
        .iter()
        .find(|evidence| evidence.hit().relative_path() == Path::new("layout.pdf"))
        .unwrap();
    assert_eq!(evidence.part().page(), Some(2));
    assert!(
        index
            .read_evidence(
                &fixture.profile,
                fixture.space,
                evidence,
                &Cancellation::default()
            )
            .unwrap()
            .contains("Rotated evidence")
    );
    println!(
        "lexical recall@3={baseline}/{}; hybrid recall@3={recall_three}/{}; hybrid MRR={:.3}",
        queries.len(),
        queries.len(),
        reciprocal / (queries.len() as f64)
    );
    assert!(recall_three > baseline && recall_three >= 7);
}

#[test]
fn hybrid_preserves_exact_source_names_against_partial_title_matches() {
    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    fixture.put(
        "a-checklist.md",
        "# Recovery checklist\nRecovery operating checklist.",
    );
    fixture.put(
        "z-guide.md",
        "# Recovery\nDurability and restart instructions.",
    );
    fixture.put("z-recovery.md", "# Operations\nRestart instructions.");
    fixture.index();
    let mut provider = TestProvider {
        revision: "test-v1",
        passages: 0,
        fail: false,
    };
    SemanticIndex::new(&fixture.index)
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &Cancellation::default(),
        )
        .unwrap();

    // The provider assigns equal similarity to every source. Filename order
    // therefore favors the partial match and must not erase exact name intent.
    for (query, expected) in [
        ("Recovery", "z-guide.md"),
        ("z-recovery", "z-recovery.md"),
        ("z-recovery.md", "z-recovery.md"),
    ] {
        let lexical = fixture.search(query, None);
        assert_eq!(
            lexical.page.search.hits[0].relative_path(),
            Path::new(expected)
        );
        assert!(lexical.page.search.hits[0].is_exact_name_match());
        let hybrid = fixture.search(query, Some(&mut provider));
        assert!(matches!(hybrid.status, SemanticStatus::Ready(_)));
        assert_eq!(
            hybrid.page.search.hits[0].relative_path(),
            Path::new(expected)
        );
        assert!(hybrid.page.search.hits[0].is_exact_name_match());
    }
}

#[test]
fn typed_hybrid_search_filters_before_top_k_and_embeds_code_and_logs() {
    use jwm_content_index::{Kind, SEARCH_RESULT_LIMIT};
    use std::time::Instant;

    struct TypedProvider {
        queries: Vec<String>,
        passages: usize,
    }

    impl EmbeddingProvider for TypedProvider {
        fn model(&self) -> EmbeddingModel {
            EmbeddingModel::new("Typed research fixture", "typed-v1", 2).unwrap()
        }

        fn embed(
            &mut self,
            kind: EmbeddingInput,
            inputs: &[&str],
            _: &Cancellation,
        ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
            if kind == EmbeddingInput::Query {
                self.queries
                    .extend(inputs.iter().map(|text| text.to_string()));
            } else {
                self.passages += inputs.len();
            }
            Ok(inputs
                .iter()
                .map(|text| {
                    if *text == "note paraphrase" || text.contains("rare-note-evidence") {
                        vec![0., 1.]
                    } else if kind == EmbeddingInput::Query || text.contains("Distractor payload") {
                        vec![1., 0.]
                    } else {
                        vec![0.6, 0.8]
                    }
                })
                .collect())
        }
    }

    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    // Every distractor outranks the PDF, code and log in unfiltered vector
    // similarity, and their count exceeds the complete nearest-candidate budget.
    let distractors = SEARCH_RESULT_LIMIT * 2 + 1;
    for index in 0..distractors {
        fixture.put(
            &format!("distractor-{index:03}.md"),
            "# Material\nDistractor payload.",
        );
    }
    fixture.put("target-note.md", "# Retained material\nrare-note-evidence");
    fixture.put("Makefile", "all:\n\t@echo rare-code-evidence\n");
    fixture.put("build.log", "2026-12-10T00:00:00Z rare-log-evidence\n");
    fs::write(
        fixture.root.path.join("target.pdf"),
        include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    fixture.index();
    let mut provider = TypedProvider {
        queries: Vec::new(),
        passages: 0,
    };
    let index = SemanticIndex::new(&fixture.index);
    let began = Instant::now();
    let coverage = index
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &Cancellation::default(),
        )
        .unwrap();
    println!(
        "typed corpus documents={} chunks={} rebuild={:?}",
        coverage.documents,
        coverage.chunks,
        began.elapsed()
    );
    assert_eq!(coverage.documents, distractors + 4);
    assert_eq!(coverage.embedded_documents, coverage.documents);
    assert!(!coverage.partial);

    for (query, expected_kind, expected_path) in [
        ("type:note note paraphrase", Kind::Note, "target-note.md"),
        ("type:pdf pdf paraphrase", Kind::Pdf, "target.pdf"),
        ("type:code code paraphrase", Kind::Code, "Makefile"),
        ("type:log log paraphrase", Kind::Log, "build.log"),
        ("type:pdf target-note.md", Kind::Pdf, "target.pdf"),
    ] {
        let began = Instant::now();
        let result = fixture.search(query, Some(&mut provider));
        println!(
            "{query:?} => {:?} elapsed={:?}",
            result
                .page
                .search
                .hits
                .first()
                .map(|hit| hit.relative_path()),
            began.elapsed()
        );
        assert!(matches!(result.status, SemanticStatus::Ready(_)));
        assert_eq!(
            result.page.search.hits[0].relative_path(),
            Path::new(expected_path)
        );
        assert!(
            result
                .page
                .search
                .hits
                .iter()
                .all(|hit| hit.kind() == expected_kind)
        );
        let evidence = &result.evidence[0];
        let text = index
            .read_evidence(
                &fixture.profile,
                fixture.space,
                evidence,
                &Cancellation::default(),
            )
            .unwrap();
        assert!(!text.is_empty());
    }
    assert_eq!(
        provider.queries,
        [
            "note paraphrase",
            "pdf paraphrase",
            "code paraphrase",
            "log paraphrase",
            "target-note.md"
        ]
    );

    let passages = provider.passages;
    index
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &Cancellation::default(),
        )
        .unwrap();
    // Only PDFs need extraction again. Unchanged code and logs reuse versions.
    assert!(provider.passages - passages < 4);

    for query in ["type:code", "type:code status:reading"] {
        let count = provider.queries.len();
        assert_eq!(
            fixture.search(query, Some(&mut provider)).status,
            SemanticStatus::FilteredLexical
        );
        assert_eq!(provider.queries.len(), count);
    }
    fixture.put("build.log", "replacement after semantic publication");
    let stale = fixture.search("type:log log paraphrase", Some(&mut provider));
    assert!(stale.page.search.hits.is_empty());
    assert!(stale.evidence.is_empty());
}

#[test]
fn hybrid_facets_admit_only_current_collected_sources_before_ranking() {
    use jwm_content_index::{MatchField, SEARCH_RESULT_LIMIT};
    use jwm_knowledge::{
        store::ReadingState,
        text_workspace::{CaptureSelection, capture_selection, register_text},
    };

    let _guard = INDEX_TEST.lock().unwrap();
    let mut fixture = Fixture::new();
    for number in 0..=SEARCH_RESULT_LIMIT * 2 {
        fixture.put(
            &format!("a-{number:03}.md"),
            "<!-- jwm-tags: ready, core -->\n# Material\n机制：这是空间中未收藏的资料。",
        );
    }
    fixture.put(
        "z-authored.md",
        "<!-- jwm-tags: ready, core -->\n# Incident investigation\nWrites were replayed at startup.",
    );
    fixture.put(
        "z-saved.txt",
        "Commit log replays acknowledged transactions.",
    );
    let cancel = Cancellation::default();
    let collection = fixture
        .profile
        .create_collection(fixture.space, "已审阅 材料")
        .unwrap();
    let mut ids = Vec::new();
    for name in ["z-authored.md", "z-saved.txt"] {
        let document = register_text(
            &mut fixture.profile,
            fixture.space,
            &fixture.root.path,
            Path::new(name),
            &cancel,
        )
        .unwrap();
        let id = document.document_id();
        fixture
            .profile
            .set_membership(fixture.space, collection, id, true)
            .unwrap();
        fixture
            .profile
            .set_reading_state(fixture.space, id, ReadingState::Reading)
            .unwrap();
        capture_selection(
            &mut fixture.profile,
            fixture.space,
            &document,
            CaptureSelection {
                request_id: &markdown::new_id().unwrap(),
                range: 0..document.text().len(),
                comment: "Checked during incident review",
                markdown_hint: None,
            },
        )
        .unwrap();
        ids.push(id.to_owned());
    }
    let saved_path = fixture.root.path.join("z-saved.txt");
    let (_, binding) = fixture
        .profile
        .document_binding(fixture.space, &ids[1])
        .unwrap()
        .unwrap();
    fixture
        .profile
        .set_document_tags(
            fixture.space,
            &ids[1],
            &saved_path,
            &binding,
            &["ready".into(), "core".into()],
        )
        .unwrap();
    fixture.index();
    let semantic = SemanticIndex::new(&fixture.index);
    let mut provider = TestProvider {
        revision: "facets-v1",
        passages: 0,
        fail: false,
    };
    semantic
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &cancel,
        )
        .unwrap();

    let query = r#"type:note tag:READY tag:core collection:"已审阅 材料" status:reading has:annotation 恢复机制"#;
    let result = fixture.search(query, Some(&mut provider));
    assert!(matches!(result.status, SemanticStatus::Ready(_)));
    assert_eq!(result.evidence.len(), 2);
    assert_eq!(
        result
            .page
            .search
            .hits
            .iter()
            .map(|hit| hit.relative_path())
            .collect::<Vec<_>>(),
        [Path::new("z-authored.md"), Path::new("z-saved.txt")]
    );
    assert!(result.page.search.hits.iter().all(|hit| {
        hit.match_fields()
            .iter()
            .any(|field| field == MatchField::Tag)
    }));

    fixture
        .profile
        .set_membership(fixture.space, collection, &ids[0], false)
        .unwrap();
    let result = fixture.search(query, Some(&mut provider));
    assert_eq!(result.evidence.len(), 1);
    assert_eq!(
        result.page.search.hits[0].relative_path(),
        Path::new("z-saved.txt")
    );
    let scope_escape = fixture.search(r#"collection:"已审阅 材料" a-000.md"#, Some(&mut provider));
    assert!(
        scope_escape
            .page
            .search
            .hits
            .iter()
            .all(|hit| hit.relative_path() == Path::new("z-saved.txt"))
    );

    fixture
        .profile
        .set_document_tags(
            fixture.space,
            &ids[1],
            &saved_path,
            &binding,
            &["ready".into()],
        )
        .unwrap();
    let empty = fixture.search(query, Some(&mut provider));
    assert!(matches!(empty.status, SemanticStatus::Ready(_)));
    assert!(empty.page.search.hits.is_empty());
    assert!(empty.evidence.is_empty());

    struct ChangesReadingState {
        writer: Store,
        space: SpaceId,
        id: String,
    }
    impl EmbeddingProvider for ChangesReadingState {
        fn model(&self) -> EmbeddingModel {
            EmbeddingModel::new("Test double", "facets-v1", 2).unwrap()
        }

        fn embed(
            &mut self,
            kind: EmbeddingInput,
            inputs: &[&str],
            _: &Cancellation,
        ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
            assert!(kind == EmbeddingInput::Query && inputs.len() == 1);
            self.writer
                .set_reading_state(self.space, &self.id, ReadingState::Organized)
                .unwrap();
            Ok(vec![vec![1., 0.]])
        }
    }
    let mut changing = ChangesReadingState {
        writer: Store::at(&fixture.directory.join("profile")).unwrap(),
        space: fixture.space,
        id: ids[1].clone(),
    };
    assert!(matches!(
        semantic.search(
            &fixture.profile,
            fixture.space,
            HybridRequest {
                query: r#"collection:"已审阅 材料" status:reading 恢复机制"#,
                roots: std::slice::from_ref(&fixture.root),
                limit: 6,
                provider: Some(&mut changing),
            },
            &cancel
        ),
        Err(TextIndexError::CursorExpired)
    ));
}

#[test]
#[ignore = "requires the digest-pinned Qwen model on a cloud-disabled local Ollama server"]
fn qwen_retrieves_typed_code_logs_and_notes_with_verified_passages() {
    use jwm_content_index::Kind;
    use std::time::Instant;

    let _guard = INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    for (name, body) in [
        (
            "permits.rs",
            "// Token bucket admission control. Permits accumulate at a steady rate up to a fixed capacity. Each client request consumes one permit, allowing short traffic bursts while preserving the sustained limit.\nfn admit(permits: &mut u32) -> bool { if *permits == 0 { return false; } *permits -= 1; true }",
        ),
        (
            "collision.rs",
            "// Separating axis theorem for convex polygons. Project both shapes onto every edge normal. If any projected interval does not overlap, the shapes do not intersect.\nfn separated(a_max: f64, b_min: f64) -> bool { a_max < b_min }",
        ),
        (
            "recovery.log",
            "2026-12-10T00:00:00Z Database restart after power failure. Replaying committed write-ahead log records restored acknowledged transactions. Incomplete transactions were rolled back.",
        ),
        (
            "cooling.log",
            "2026-12-10T00:00:00Z Thermal alarm. Cooling fan stopped and the processor temperature exceeded its safe threshold. The controller reduced processor frequency to prevent overheating.",
        ),
        (
            "display.md",
            "# Display scaling\nDivide physical pixel coordinates by the output device scale factor to obtain logical toolkit layout coordinates.",
        ),
        (
            "heat.md",
            "# Heat transfer\nEnergy moves from warmer to cooler regions through conduction in solids, fluid convection, and thermal radiation.",
        ),
    ] {
        fixture.put(name, body);
    }
    fs::write(
        fixture.root.path.join("layout.pdf"),
        include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    fixture.index();
    let mut provider = LocalOllama::new(
        std::env::var("JWM_SEMANTIC_EVAL_PORT")
            .ok()
            .and_then(|port| port.parse().ok())
            .unwrap_or(11434),
    );
    let index = SemanticIndex::new(&fixture.index);
    let began = Instant::now();
    let coverage = index
        .rebuild(
            &fixture.profile,
            fixture.space,
            std::slice::from_ref(&fixture.root),
            &mut provider,
            &Cancellation::default(),
        )
        .unwrap();
    println!(
        "typed Qwen documents={} chunks={} rebuild={:?}",
        coverage.documents,
        coverage.chunks,
        began.elapsed()
    );
    assert_eq!(coverage.embedded_documents, 7);
    let cases = [
        (
            "type:code How can we allow brief spikes while enforcing an average request quota?",
            Kind::Code,
            "permits.rs",
        ),
        (
            "type:code 怎样判断两个凸多边形是否相交？",
            Kind::Code,
            "collision.rs",
        ),
        (
            "type:log How were acknowledged writes recovered after the unexpected outage?",
            Kind::Log,
            "recovery.log",
        ),
        (
            "type:log 散热组件为何会触发告警并降低处理器速度？",
            Kind::Log,
            "cooling.log",
        ),
        (
            "type:note How do physical screen positions become device-independent layout units?",
            Kind::Note,
            "display.md",
        ),
        (
            "type:note 热量如何从较热区域传递到较冷区域？",
            Kind::Note,
            "heat.md",
        ),
        ("type:pdf rotated evidence", Kind::Pdf, "layout.pdf"),
    ];
    let mut correct = 0;
    for (query, kind, expected) in cases {
        let began = Instant::now();
        let result = fixture.search(query, Some(&mut provider));
        assert!(matches!(result.status, SemanticStatus::Ready(_)));
        assert!(result.page.search.hits.iter().all(|hit| hit.kind() == kind));
        let rank = result
            .page
            .search
            .hits
            .iter()
            .position(|hit| hit.relative_path() == Path::new(expected));
        println!(
            "{query:?} => {expected:?} rank={:?} elapsed={:?}",
            rank.map(|rank| rank + 1),
            began.elapsed()
        );
        correct += usize::from(rank == Some(0));
        let evidence = result
            .evidence
            .iter()
            .find(|evidence| evidence.hit().relative_path() == Path::new(expected))
            .unwrap();
        assert!(
            !index
                .read_evidence(
                    &fixture.profile,
                    fixture.space,
                    evidence,
                    &Cancellation::default()
                )
                .unwrap()
                .is_empty()
        );
    }
    println!("typed Qwen recall@1={correct}/{}", cases.len());
    assert_eq!(correct, cases.len());
}
