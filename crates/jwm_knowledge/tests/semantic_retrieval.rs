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
    assert_eq!(
        fixture.search("机制", Some(&mut provider)).status,
        SemanticStatus::NeedsIndex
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
