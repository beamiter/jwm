#![cfg(target_os = "linux")]

use jwm_content_index::{
    Kind, MatchField, QuestionAfter, QuestionRanking, QuestionRequest, QuestionTokenizer,
    RankedResearchRequest, ResearchRank, ResearchWork, Root, Store,
};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey};
use std::{
    cmp::Ordering,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
static INDEX_FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-research-relevance-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn root(&self) -> Root {
        let path = self.0.join("sources");
        fs::create_dir(&path).unwrap();
        let metadata = path.metadata().unwrap();
        Root {
            path,
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn literal_bm25_pages_preserve_exact_ranks_filters_and_continuations() {
    let _worker = INDEX_FIXTURE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root();
    for (name, text) in [
        (
            "00-weak.md",
            format!("# Weak\nBERT {}\n", "background ".repeat(100)),
        ),
        (
            "98-dense.md",
            format!("# Dense\n<!-- jwm-tags: lab -->\n{}\n", "BERT ".repeat(20)),
        ),
        (
            "99-dense.md",
            format!("# Dense\n<!-- jwm-tags: lab -->\n{}\n", "BERT ".repeat(20)),
        ),
        ("exact-title.md", "# BERT\nOne description.\n".into()),
        ("BERT.md", "# Different heading\nA description.\n".into()),
        (
            "exact-tag.md",
            "# Tag\n<!-- jwm-tags: BERT -->\nBERT\n".into(),
        ),
    ] {
        fs::write(root.path.join(name), text).unwrap();
    }
    let directory = fixture.0.join("catalog");
    let mut store = Store::at(&directory).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let terms = ["BERT".into()];
    let statistics = store
        .question_statistics(&scope, &terms, QuestionTokenizer::Trigram, &cancel)
        .unwrap()
        .unwrap();
    let ranking = QuestionRanking::from_catalogs(&[statistics], 1).unwrap();
    let base = QuestionRequest {
        terms: &terms,
        tokenizer: QuestionTokenizer::Trigram,
        kind: Some(Kind::Note),
        tags: &[],
        include_non_markdown: false,
        ranking: Some(&ranking),
        required_phrases: &[],
        after: None,
        limit: 1,
        cancel: &cancel,
    };
    let first = store
        .search_research_literal_page(&scope, base)
        .unwrap()
        .unwrap();
    assert!(first.has_more);
    assert_eq!(
        first.hits[0].ranked.hit.relative_path(),
        Path::new("98-dense.md")
    );
    assert!(first.hits[0].ranked.fields.contains(MatchField::Body));
    let last = &first.hits[0];
    let second = store
        .search_research_literal_page(
            &scope,
            QuestionRequest {
                after: Some(QuestionAfter {
                    score: last.score,
                    root_order: Ordering::Equal,
                    relative: last.ranked.hit.relative_path(),
                }),
                limit: 10,
                ..QuestionRequest {
                    terms: &terms,
                    tokenizer: QuestionTokenizer::Trigram,
                    kind: Some(Kind::Note),
                    tags: &[],
                    include_non_markdown: false,
                    ranking: Some(&ranking),
                    required_phrases: &[],
                    after: None,
                    limit: 10,
                    cancel: &cancel,
                }
            },
        )
        .unwrap()
        .unwrap();
    assert!(!second.has_more);
    assert_eq!(
        second
            .hits
            .iter()
            .map(|item| item.ranked.hit.relative_path())
            .collect::<Vec<_>>(),
        [Path::new("99-dense.md"), Path::new("00-weak.md")],
    );
    let tags = ["LAB".into()];
    let filtered = store
        .search_research_literal_page(
            &scope,
            QuestionRequest {
                terms: &terms,
                tokenizer: QuestionTokenizer::Trigram,
                kind: Some(Kind::Note),
                tags: &tags,
                include_non_markdown: false,
                ranking: None,
                required_phrases: &[],
                after: None,
                limit: 10,
                cancel: &cancel,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(filtered.hits.len(), 2);
    assert!(
        filtered
            .hits
            .iter()
            .all(|hit| hit.ranked.fields.contains(MatchField::Tag))
    );

    // The existing literal page keeps its path ordering and exact exclusions.
    let legacy = store
        .search_research_rank_page(
            &scope,
            RankedResearchRequest {
                query: "BERT",
                kind: Some(Kind::Note),
                tags: &[],
                include_non_markdown: false,
                rank: ResearchRank::Lexical,
                after_relative: None,
                limit: 10,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(legacy.hits.len(), 3);
    assert_eq!(legacy.hits[0].hit.relative_path(), Path::new("00-weak.md"));

    let db = rusqlite::Connection::open(directory.join("content.sqlite")).unwrap();
    db.execute_batch(
        "DROP TRIGGER docs_question_en_insert;
         DROP TRIGGER docs_question_en_delete;
         DROP TRIGGER docs_question_en_update;
         DROP TABLE question_en;",
    )
    .unwrap();
    drop(db);
    assert!(!store.english_question_available().unwrap());
    let plain = |terms, tokenizer, cancel| QuestionRequest {
        terms,
        tokenizer,
        kind: Some(Kind::Note),
        tags: &[],
        include_non_markdown: false,
        ranking: None,
        required_phrases: &[],
        after: None,
        limit: 10,
        cancel,
    };
    assert_eq!(
        store
            .search_research_literal_page(
                &scope,
                plain(&terms, QuestionTokenizer::Trigram, &cancel)
            )
            .unwrap()
            .unwrap()
            .hits
            .len(),
        3,
    );
    assert!(
        store
            .search_research_literal_page(
                &scope,
                plain(&terms, QuestionTokenizer::EnglishPorter, &cancel),
            )
            .is_err()
    );
    let path_terms = ["src/BERT".into()];
    assert!(
        store
            .search_research_literal_page(
                &scope,
                plain(&path_terms, QuestionTokenizer::Trigram, &cancel)
            )
            .is_err()
    );
    let aborted = Cancellation::default();
    aborted.cancel();
    assert!(
        store
            .search_research_literal_page(
                &scope,
                plain(&terms, QuestionTokenizer::Trigram, &aborted)
            )
            .is_err()
    );
    store.revoke(&root).unwrap();
    assert!(
        store
            .search_research_literal_page(
                &scope,
                plain(&terms, QuestionTokenizer::Trigram, &cancel)
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn global_question_statistics_reject_shared_multi_root_catalogs() {
    let _worker = INDEX_FIXTURE.lock().unwrap();
    let fixture = Fixture::new();
    let first = fixture.root();
    fs::write(first.path.join("first.md"), "# First\nJournal recovery.").unwrap();
    let second_path = fixture.0.join("other");
    fs::create_dir(&second_path).unwrap();
    fs::write(
        second_path.join("second.md"),
        "# Second\nUnrelated material.",
    )
    .unwrap();
    let metadata = second_path.metadata().unwrap();
    let second = Root {
        path: second_path,
        identity: FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
    };
    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    let cancel = Cancellation::default();
    for root in [&first, &second] {
        store.enable(root).unwrap();
        store.rebuild_research(root, &cancel, || Ok(())).unwrap();
    }
    let scope = store.scope_at(&first.path).unwrap().unwrap();
    let error = store
        .question_statistics(
            &scope,
            &["journal".into()],
            QuestionTokenizer::Trigram,
            &cancel,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("one published root per catalog"));
}

#[test]
fn research_relevance_ranks_exact_names_before_literal_path_and_body() {
    let _worker = INDEX_FIXTURE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root();
    let raw = PathBuf::from(std::ffi::OsString::from_vec(b"notes/z-\xff\n.md".to_vec()));
    let raw_second = PathBuf::from(std::ffi::OsString::from_vec(b"notes/z-\xfe\n.md".to_vec()));
    let fixtures = [
        (
            Path::new("00-body.md"),
            "# Elsewhere\n\nmentions playlist-pos internally.\n",
        ),
        (
            Path::new("01-title.md"),
            "# Playlist-Pos\n\n<!-- jwm-tags: Work -->\n",
        ),
        (
            Path::new("a/playlist-pos.md"),
            "# Different heading\n\n<!-- jwm-tags: Work -->\n",
        ),
        (Path::new("b/playlist-pos.rs"), "// implementation\n"),
        (Path::new("c/playlist-pos.md"), "# playlist-pos\n"),
        (&raw, "# 星云    观测\nalpha.\n"),
        (&raw_second, "# 星云  观测\n"),
        (
            Path::new("日志/record.log"),
            "startup\nreports quartz and 星云.\n",
        ),
    ];
    for (relative, text) in fixtures {
        let path = root.path.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let display_prefix = "L".repeat(180);
    let complete_title = format!("{display_prefix} after the display label limit");
    fs::write(
        root.path.join("long-title.md"),
        format!("# {complete_title}\n"),
    )
    .unwrap();

    let cancel = Cancellation::default();
    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    store.enable(&root).unwrap();
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    assert_eq!(
        store.research_relevance_current(&scope).unwrap(),
        Some(true)
    );

    assert_eq!(
        store
            .research_name_presence(&scope, "Playlist-Pos")
            .unwrap(),
        Some((true, true))
    );
    assert_eq!(
        store.research_name_presence(&scope, "星云 观测").unwrap(),
        Some((true, true))
    );
    assert_eq!(
        store
            .research_name_presence(&scope, "mentions playlist-pos internally")
            .unwrap(),
        Some((true, false))
    );

    let base = RankedResearchRequest {
        query: "Playlist-Pos",
        kind: None,
        tags: &[],
        include_non_markdown: false,
        rank: ResearchRank::ExactTitle,
        after_relative: None,
        limit: 1,
    };
    let search = |request| {
        store
            .search_research_rank_page(&scope, request)
            .unwrap()
            .unwrap()
    };
    let exact = search(base);
    assert!(exact.has_more);
    assert_eq!(exact.hits[0].hit.relative_path(), Path::new("01-title.md"));
    let witnesses = exact.hits[0].fields;
    assert!(witnesses.contains(MatchField::Title));
    assert!(!witnesses.contains(MatchField::Filename));
    let continued = search(RankedResearchRequest {
        after_relative: Some(exact.hits[0].hit.relative_path()),
        ..base
    });
    assert!(!continued.has_more);
    assert_eq!(
        continued.hits[0].hit.relative_path(),
        Path::new("c/playlist-pos.md")
    );

    let filenames = search(RankedResearchRequest {
        rank: ResearchRank::ExactFilename,
        limit: 10,
        ..base
    });
    let paths = filenames
        .hits
        .iter()
        .map(|ranked| ranked.hit.relative_path())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            Path::new("a/playlist-pos.md"),
            Path::new("b/playlist-pos.rs")
        ]
    );
    assert_eq!(
        filenames.hits[1].fields.iter().collect::<Vec<_>>(),
        [MatchField::Filename, MatchField::Path]
    );
    let full_filename = search(RankedResearchRequest {
        query: "PLAYLIST-POS.RS",
        rank: ResearchRank::ExactFilename,
        ..base
    });
    assert_eq!(full_filename.hits[0].hit.kind, Kind::Code);
    assert!(
        search(RankedResearchRequest {
            query: &display_prefix,
            ..base
        })
        .hits
        .is_empty()
    );
    assert_eq!(
        search(RankedResearchRequest {
            query: &complete_title,
            ..base
        })
        .hits[0]
            .hit
            .relative_path(),
        Path::new("long-title.md")
    );
    let lexical = search(RankedResearchRequest {
        rank: ResearchRank::Lexical,
        limit: 10,
        ..base
    });
    assert_eq!(lexical.hits.len(), 1);
    assert_eq!(lexical.hits[0].hit.relative_path(), Path::new("00-body.md"));
    assert!(lexical.hits[0].fields.contains(MatchField::Body));
    assert!(!lexical.hits[0].fields.contains(MatchField::Title));

    let cjk = search(RankedResearchRequest {
        query: "\"星云  观测\"",
        limit: 10,
        ..base
    });
    assert_eq!(
        cjk.hits
            .iter()
            .map(|ranked| ranked.hit.relative_path())
            .collect::<Vec<_>>(),
        [&raw_second, &raw]
    );
    let mixed = search(RankedResearchRequest {
        query: "日志 quartz",
        kind: Some(Kind::Log),
        rank: ResearchRank::Lexical,
        ..base
    });
    assert_eq!(
        mixed.hits[0].fields.iter().collect::<Vec<_>>(),
        [MatchField::Path, MatchField::Body]
    );
    let newline_path = search(RankedResearchRequest {
        query: "观测 alpha",
        rank: ResearchRank::Lexical,
        ..base
    });
    assert_eq!(newline_path.hits[0].hit.relative_path(), raw);
    assert!(newline_path.hits[0].fields.contains(MatchField::Body));

    let tags = ["WORK".to_owned()];
    let tagged = search(RankedResearchRequest {
        tags: &tags,
        ..base
    });
    assert_eq!(tagged.hits.len(), 1);
    assert!(!tagged.has_more);
    assert!(tagged.hits[0].fields.contains(MatchField::Tag));
    let candidates = search(RankedResearchRequest {
        tags: &tags,
        include_non_markdown: true,
        rank: ResearchRank::ExactFilename,
        limit: 10,
        ..base
    });
    assert_eq!(candidates.hits.len(), 2);
    assert!(candidates.hits[0].fields.contains(MatchField::Tag));
    assert!(!candidates.hits[1].fields.contains(MatchField::Tag));
    let filter_only = search(RankedResearchRequest {
        query: "   ",
        tags: &tags,
        ..base
    });
    assert!(filter_only.hits.is_empty());
    let filter_only = search(RankedResearchRequest {
        query: "",
        tags: &tags,
        limit: 10,
        rank: ResearchRank::Lexical,
        ..base
    });
    assert_eq!(filter_only.hits.len(), 2);
    assert_eq!(
        filter_only.hits[0].fields.iter().collect::<Vec<_>>(),
        [MatchField::Tag]
    );

    store.revoke(&root).unwrap();
    assert_eq!(store.research_relevance_current(&scope).unwrap(), None);
    assert!(
        store
            .search_research_rank_page(&scope, base)
            .unwrap()
            .is_none()
    );
}

#[test]
fn old_research_names_rebuild_and_follow_durable_incremental_checkpoints() {
    let _worker = INDEX_FIXTURE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root();
    let state = fixture.0.join("catalog");
    let path = root.path.join("tracked.md");
    fs::write(&path, "# Original name\n设备甲乙需要复位。\n").unwrap();
    let cancel = Cancellation::default();
    let mut store = Store::at(&state).unwrap();
    store.enable(&root).unwrap();
    store.rebuild_text(&root, &cancel, || Ok(())).unwrap();
    let old = store.scope_at(&root.path).unwrap().unwrap();
    assert_eq!(store.research_relevance_current(&old).unwrap(), Some(false));
    let original = RankedResearchRequest {
        query: "original name",
        kind: None,
        tags: &[],
        include_non_markdown: false,
        rank: ResearchRank::ExactTitle,
        after_relative: None,
        limit: 1,
    };
    assert!(
        store
            .search_research_rank_page(&old, original)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    let lexical = RankedResearchRequest {
        rank: ResearchRank::Lexical,
        ..original
    };
    assert_eq!(
        store
            .search_research_rank_page(&old, lexical)
            .unwrap()
            .unwrap()
            .hits
            .len(),
        1
    );
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let initial = store.scope_at(&root.path).unwrap().unwrap();
    let han_page = |store: &Store, scope, term: &str| {
        store
            .search_research_question_page(
                scope,
                QuestionRequest {
                    terms: &[term.to_owned()],
                    tokenizer: QuestionTokenizer::HanBigram,
                    kind: Some(Kind::Note),
                    tags: &[],
                    include_non_markdown: false,
                    ranking: None,
                    required_phrases: &[],
                    after: None,
                    limit: 1,
                    cancel: &cancel,
                },
            )
            .unwrap()
    };
    assert!(han_page(&store, &old, "甲乙").is_none());
    assert_eq!(han_page(&store, &initial, "甲乙").unwrap().hits.len(), 1);
    assert_eq!(
        store.research_relevance_current(&initial).unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .search_research_rank_page(&initial, original)
            .unwrap()
            .unwrap()
            .hits
            .len(),
        1
    );
    assert!(
        store
            .search_research_rank_page(&initial, lexical)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );

    fs::write(&path, "# Current name\n设备丙丁需要复位。\n").unwrap();
    let change = IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: path.file_name().unwrap().into(),
    };
    store
        .enqueue_research_files(&root, &[change], &cancel)
        .unwrap();
    let pending = store.scope_at(&root.path).unwrap().unwrap();
    assert!(han_page(&store, &pending, "甲乙").unwrap().hits.is_empty());
    assert_eq!(
        store.research_relevance_current(&pending).unwrap(),
        Some(true)
    );
    assert!(
        store
            .search_research_rank_page(&pending, original)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );
    drop(store);
    let mut store = Store::open_existing(&state).unwrap().unwrap();
    assert_eq!(
        store
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    let published = store.scope_at(&root.path).unwrap().unwrap();
    assert!(
        han_page(&store, &published, "甲乙")
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(han_page(&store, &published, "丙丁").unwrap().hits.len(), 1);
    assert_eq!(
        store.research_relevance_current(&published).unwrap(),
        Some(true)
    );
    assert!(
        store
            .search_research_rank_page(&published, original)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    let current = RankedResearchRequest {
        query: "Current name",
        ..original
    };
    let result = store
        .search_research_rank_page(&published, current)
        .unwrap()
        .unwrap();
    assert_eq!(result.hits[0].hit.path(), path);
    store.confirm(&result.hits[0].hit, &cancel).unwrap();

    let moved = fixture.0.join("temporarily-moved");
    fs::rename(&root.path, &moved).unwrap();
    fs::create_dir(&root.path).unwrap();
    fs::write(&path, "# Current name\n").unwrap();
    assert!(
        store
            .search_research_rank_page(&published, current)
            .unwrap()
            .is_none()
    );
}
