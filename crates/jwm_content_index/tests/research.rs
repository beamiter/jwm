#![cfg(target_os = "linux")]

use jwm_content_index::{
    Kind, MatchField, PdfCoverage, RankedResearchRequest, ResearchRank, ResearchWork, Root,
    SEARCH_RESULT_LIMIT, Store, research_terms,
};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("jwm-research-{}-{nonce}", std::process::id()));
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

fn relative(number: usize) -> PathBuf {
    let extension = if number.is_multiple_of(2) {
        "md"
    } else {
        "txt"
    };
    PathBuf::from(format!(
        "shelf-{:03}/document-{number:05}.{extension}",
        number / 100
    ))
}

fn write_document(root: &Path, number: usize, body: &str) -> usize {
    let path = root.join(relative(number));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    body.len()
}

#[test]
#[ignore = "independent 100,000-document research acceptance; run by name in release"]
fn indexes_one_hundred_thousand_research_documents() {
    const DOCUMENTS: usize = 100_000;
    const RUNS: usize = 32;
    let fixture = Fixture::new();
    let root = fixture.root();
    let began = Instant::now();
    let filler = "A research note records observations on a local corpus and identifies the original source.\n"
        .repeat(10);
    for number in 0..DOCUMENTS {
        let (cjk, tags) = if number.is_multiple_of(2) {
            ("研究", "<!-- jwm-tags: 位姿 -->\n\n")
        } else {
            ("实测", "")
        };
        let content = format!(
            "{tags}# Catalog document {number:05}\nContact constraint review · jwm_core playlist-pos {cjk} archive-id-{number:05}\n{filler}"
        );
        write_document(&root.path, number, &content);
    }
    let fixture_time = began.elapsed();

    let state = fixture.0.join("catalog");
    let cancel = Cancellation::default();
    let mut store = Store::at(&state).unwrap();
    store.enable(&root).unwrap();
    let began = Instant::now();
    let cold = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let cold_time = began.elapsed();
    assert_eq!((cold.indexed, cold.reused, cold.skipped), (DOCUMENTS, 0, 0));
    let scope = store.scope_at(&root.path).unwrap().unwrap();

    let mut after: Option<PathBuf> = None;
    let mut seen = 0;
    let began = Instant::now();
    loop {
        let response = store
            .search_research_scope_page(&scope, "", after.as_deref(), SEARCH_RESULT_LIMIT)
            .unwrap()
            .unwrap();
        for hit in &response.hits {
            assert_eq!(hit.relative_path(), relative(seen));
            assert_eq!(hit.kind, Kind::Note);
            seen += 1;
        }
        if !response.has_more {
            break;
        }
        after = response.hits.last().map(|hit| hit.relative_path().into());
    }
    let traversal_time = began.elapsed();
    assert_eq!(seen, DOCUMENTS);

    let deep_start = relative(DOCUMENTS - 246);
    let mut deep_after = deep_start.clone();
    let mut seen = DOCUMENTS - 245;
    for expected_size in [SEARCH_RESULT_LIMIT, SEARCH_RESULT_LIMIT, 5] {
        let response = store
            .search_research_scope_page(
                &scope,
                "\"contact constraint\"",
                Some(&deep_after),
                SEARCH_RESULT_LIMIT,
            )
            .unwrap()
            .unwrap();
        assert_eq!(response.hits.len(), expected_size);
        assert_eq!(response.has_more, expected_size == SEARCH_RESULT_LIMIT);
        for hit in &response.hits {
            assert_eq!(hit.relative_path(), relative(seen));
            seen += 1;
        }
        deep_after = response.hits.last().unwrap().relative_path().into();
    }
    assert_eq!(seen, DOCUMENTS);
    let short_tail = store
        .search_research_scope_page(&scope, "研究", Some(&deep_start), SEARCH_RESULT_LIMIT)
        .unwrap()
        .unwrap();
    assert_eq!(short_tail.hits.len(), 120);
    assert!(short_tail.has_more);
    for (number, hit) in (DOCUMENTS - 244..).step_by(2).zip(&short_tail.hits) {
        assert_eq!(hit.relative_path(), relative(number));
    }

    let mut p95_samples = Vec::new();
    let mut ranked_p95_samples = Vec::new();
    for (query, expected_first, expected_count) in [
        ("\"contact constraint\"", 0, SEARCH_RESULT_LIMIT),
        ("jwm_core playlist-pos", 0, SEARCH_RESULT_LIMIT),
        ("研究", 0, SEARCH_RESULT_LIMIT),
        ("实测", 1, SEARCH_RESULT_LIMIT),
        ("archive-id-99999", DOCUMENTS - 1, 1),
        ("缺席", 0, 0),
    ] {
        let mut timings = Vec::new();
        let mut ranked_timings = Vec::new();
        for sample in 0..=RUNS {
            let began = Instant::now();
            let response = store
                .search_research_scope_page(&scope, query, None, SEARCH_RESULT_LIMIT)
                .unwrap()
                .unwrap();
            if sample > 0 {
                timings.push(began.elapsed());
            }
            assert_eq!(response.hits.len(), expected_count);
            if let Some(first) = response.hits.first() {
                assert_eq!(first.relative_path(), relative(expected_first));
            }
            let began = Instant::now();
            let mut ranked = Vec::new();
            let mut ranked_has_more = false;
            for rank in [
                ResearchRank::ExactTitle,
                ResearchRank::ExactFilename,
                ResearchRank::ExactTag,
                ResearchRank::ExactPhrase,
                ResearchRank::Lexical,
            ] {
                let page = store
                    .search_research_rank_page(
                        &scope,
                        RankedResearchRequest {
                            query,
                            kind: None,
                            tags: &[],
                            include_non_markdown: false,
                            rank,
                            after_relative: None,
                            limit: SEARCH_RESULT_LIMIT,
                        },
                    )
                    .unwrap()
                    .unwrap();
                if rank < ResearchRank::ExactPhrase {
                    assert!(page.hits.is_empty());
                }
                ranked.extend(page.hits);
                ranked_has_more = page.has_more;
                // Match the reader's bounded page assembly across disjoint ranks.
                if ranked.len() >= SEARCH_RESULT_LIMIT {
                    break;
                }
            }
            if sample > 0 {
                ranked_timings.push(began.elapsed());
            }
            assert_eq!(ranked_has_more, response.has_more);
            assert_eq!(ranked.len(), response.hits.len());
            for (hit, ordinary) in ranked.iter().zip(&response.hits) {
                assert_eq!(hit.hit.relative_path(), ordinary.relative_path());
                assert!(hit.fields.contains(MatchField::Body));
            }
        }
        timings.sort_unstable();
        ranked_timings.sort_unstable();
        let p95 = timings[(RUNS * 95).div_ceil(100) - 1];
        p95_samples.push((query, p95));
        ranked_p95_samples.push((query, ranked_timings[(RUNS * 95).div_ceil(100) - 1]));
    }

    let tag_request = RankedResearchRequest {
        query: "位姿",
        kind: Some(Kind::Note),
        tags: &[],
        include_non_markdown: false,
        rank: ResearchRank::ExactTag,
        after_relative: Some(&deep_start),
        limit: SEARCH_RESULT_LIMIT,
    };
    let mut tag_timings = Vec::new();
    for sample in 0..=RUNS {
        let began = Instant::now();
        let matches = store
            .search_research_rank_page(&scope, tag_request)
            .unwrap()
            .unwrap();
        if sample > 0 {
            tag_timings.push(began.elapsed());
        }
        assert_eq!(matches.hits.len(), SEARCH_RESULT_LIMIT);
        assert!(matches.has_more);
        for (number, hit) in (DOCUMENTS - 244..).step_by(2).zip(&matches.hits) {
            assert_eq!(hit.hit.relative_path(), relative(number));
            assert!(hit.fields.contains(MatchField::Tag));
        }
    }
    tag_timings.sort_unstable();
    ranked_p95_samples.push((
        "位姿 (deep tag seek)",
        tag_timings[(RUNS * 95).div_ceil(100) - 1],
    ));

    let renamed = root.path.join("shelf-999/renamed-research.txt");
    fs::rename(root.path.join(relative(DOCUMENTS - 3)), &renamed).unwrap();
    fs::remove_file(root.path.join(relative(DOCUMENTS - 2))).unwrap();
    write_document(
        &root.path,
        DOCUMENTS - 1,
        "Changed edition revised-example\n",
    );
    let began = Instant::now();
    let incremental = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let incremental_time = began.elapsed();
    assert_eq!(
        (incremental.indexed, incremental.reused, incremental.skipped),
        (DOCUMENTS - 1, DOCUMENTS - 3, 0)
    );
    assert!(
        store
            .search_research_scope_page(&scope, "研究", Some(&deep_start), SEARCH_RESULT_LIMIT)
            .unwrap()
            .is_none()
    );
    drop(store);
    let store = Store::open_existing(&state).unwrap().unwrap();
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    for (query, expected) in [
        ("archive-id-99997", Some(renamed.as_path())),
        ("archive-id-99998", None),
        ("archive-id-99999", None),
        (
            "revised-example",
            Some(root.path.join(relative(DOCUMENTS - 1)).as_path()),
        ),
    ] {
        let response = store
            .search_research_scope_page(&scope, query, None, 2)
            .unwrap()
            .unwrap();
        assert_eq!(response.hits.len(), usize::from(expected.is_some()));
        assert_eq!(
            response.hits.first().map(|hit| hit.path()).as_deref(),
            expected
        );
    }

    let status = fs::read_to_string("/proc/self/status").unwrap();
    let peak_kib: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let catalog_bytes: u64 = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    eprintln!(
        "100k research core: fixture {fixture_time:?}; cold {cold_time:?}; all keysets {traversal_time:?}; \
         incremental {incremental_time:?}; process peak RSS {peak_kib} KiB; catalog files {catalog_bytes} bytes; \
         warm engine P95 {p95_samples:?}; warm all-ranks P95 {ranked_p95_samples:?}"
    );
    assert!(peak_kib < 320 * 1024, "peak RSS was {peak_kib} KiB");
    for (query, p95) in p95_samples.into_iter().chain(ranked_p95_samples) {
        assert!(
            p95 <= Duration::from_millis(250),
            "{query:?} had P95 {p95:?}"
        );
    }
}

#[test]
fn indexes_ten_thousand_documents_incrementally_and_pages_the_exact_snapshot() {
    const DOCUMENTS: usize = 10_000;
    let fixture = Fixture::new();
    let root = fixture.root();
    let filler =
        "A baseline text document keeps enough repeated surrounding words for lexical retrieval.\n"
            .repeat(11);
    let mut corpus_bytes = 0;
    for number in 0..DOCUMENTS {
        let cjk = if number.is_multiple_of(2) {
            "研究"
        } else {
            "验证"
        };
        let body = format!(
            "# Research document {number:05}\nContact constraint review · jwm_core playlist-pos {cjk} archive-id-{number:05}\n{filler}"
        );
        corpus_bytes += write_document(&root.path, number, &body);
    }
    assert!(corpus_bytes > 8 * 1024 * 1024);
    fs::write(
        root.path.join("not-text.txt"),
        b"\x00\xff invalid text body",
    )
    .unwrap();

    let state = fixture.0.join("catalog");
    let mut store = Store::at(&state).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    assert!(store.rebuild_text(&root, &cancel, || Ok(())).is_err());
    assert!(!store.indexed(&root).unwrap());

    let began = Instant::now();
    let first = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let cold = began.elapsed();
    assert_eq!(
        (first.indexed, first.reused, first.skipped),
        (DOCUMENTS, 0, 1)
    );
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let mut previous = None;
    let mut read = 0;
    loop {
        let page = store
            .search_research_scope_page(
                &scope,
                "\"contact constraint\"",
                previous.as_deref(),
                SEARCH_RESULT_LIMIT,
            )
            .unwrap()
            .unwrap();
        assert!(page.hits.len() <= SEARCH_RESULT_LIMIT);
        for hit in &page.hits {
            assert_eq!(hit.kind, Kind::Note);
            assert_eq!(
                hit.relative_path().as_os_str().as_bytes(),
                relative(read).as_os_str().as_bytes()
            );
            read += 1;
        }
        if !page.has_more {
            break;
        }
        previous = Some(page.hits.last().unwrap().relative_path().to_path_buf());
    }
    assert_eq!(read, DOCUMENTS);
    assert_eq!(
        research_terms("\"Contact Constraint\" playlist-pos 研究"),
        ["contact constraint", "playlist-pos", "研究"]
    );
    assert!(
        store
            .search_research_scope_page(&scope, "\"constraint contact\"", None, 1)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(
        store
            .search_research_scope_page(&scope, "not-text", None, 1)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );

    let mut timings = Vec::new();
    for query in [
        "\"contact constraint\"",
        "jwm_core playlist-pos",
        "研究",
        "archive-id-09999",
    ] {
        store
            .search_research_scope_page(&scope, query, None, SEARCH_RESULT_LIMIT)
            .unwrap()
            .unwrap();
        for _ in 0..15 {
            let began = Instant::now();
            let page = store
                .search_research_scope_page(&scope, query, None, SEARCH_RESULT_LIMIT)
                .unwrap()
                .unwrap();
            timings.push(began.elapsed());
            assert!(!page.hits.is_empty());
        }
    }
    timings.sort_unstable();
    let p95 = timings[(timings.len() * 95).div_ceil(100) - 1];

    for number in 0..10 {
        write_document(
            &root.path,
            number,
            "Revised corpus document. updated-research-edition\n",
        );
    }
    for number in [10, 11] {
        fs::remove_file(root.path.join(relative(number))).unwrap();
        write_document(
            &root.path,
            DOCUMENTS + number - 10,
            "Added corpus document. updated-research-edition\n",
        );
    }
    let reader = Store::open_existing(&state).unwrap().unwrap();
    let rejected = store.rebuild_research(&root, &cancel, || {
        assert_eq!(reader.scope_at(&root.path)?.as_ref(), Some(&scope));
        assert!(
            reader
                .search_research_scope_page(&scope, "updated-research-edition", None, 1)?
                .unwrap()
                .hits
                .is_empty()
        );
        Err("publication no longer authorized".into())
    });
    assert!(rejected.is_err());
    assert_eq!(store.scope_at(&root.path).unwrap().as_ref(), Some(&scope));
    let began = Instant::now();
    let incremental = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let refresh = began.elapsed();
    assert_eq!(
        (incremental.indexed, incremental.reused, incremental.skipped),
        (DOCUMENTS, DOCUMENTS - 12, 1)
    );
    assert!(
        store
            .search_research_scope_page(
                &scope,
                "\"contact constraint\"",
                Some(&relative(119)),
                SEARCH_RESULT_LIMIT
            )
            .unwrap()
            .is_none()
    );
    let current = store.scope_at(&root.path).unwrap().unwrap();
    assert_eq!(
        store
            .search_research_scope_page(&current, "updated-research-edition", None, 20)
            .unwrap()
            .unwrap()
            .hits
            .len(),
        12
    );
    assert!(
        store
            .search_research_scope_page(&current, "archive-id-00010", None, 1)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    eprintln!(
        "research-index documents={DOCUMENTS} corpus_bytes={corpus_bytes} cold_ms={:.1} incremental_ms={:.1} reused={} warm_first_page_engine_p95_ms={:.1} samples={}",
        cold.as_secs_f64() * 1000.0,
        refresh.as_secs_f64() * 1000.0,
        incremental.reused,
        p95.as_secs_f64() * 1000.0,
        timings.len()
    );
}

#[test]
#[ignore = "requires installed Poppler PDF tools"]
fn groups_pdf_page_matches_and_reports_unavailable_body_extraction() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::write(
        root.path.join("reference.pdf"),
        include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    fs::write(root.path.join("damaged-source.pdf"), b"not a PDF").unwrap();
    fs::write(root.path.join("source.txt"), "Non-PDF catalog text.\n").unwrap();
    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    assert_eq!(store.rebuild(&root, &cancel).unwrap().indexed, 1);
    assert!(store.search("reference", None).unwrap().hits.is_empty());
    let scan = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!(
        (
            scan.indexed,
            scan.reused,
            scan.pdf_unavailable,
            scan.pdf_partial,
            scan.pdf_text_pages
        ),
        (3, 0, 1, 0, 2)
    );
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let filename = RankedResearchRequest {
        query: "reference.pdf",
        kind: Some(Kind::Pdf),
        tags: &[],
        include_non_markdown: false,
        rank: ResearchRank::ExactFilename,
        after_relative: None,
        limit: 1,
    };
    let known_pdf = store
        .search_research_rank_page(&scope, filename)
        .unwrap()
        .unwrap();
    assert_eq!(
        known_pdf.hits[0].fields.iter().collect::<Vec<_>>(),
        [MatchField::Filename, MatchField::Path]
    );
    let exact_title = RankedResearchRequest {
        rank: ResearchRank::ExactTitle,
        ..filename
    };
    assert!(
        store
            .search_research_rank_page(&scope, exact_title)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    let hits = store
        .search_research_scope_page(&scope, "evidence", None, 10)
        .unwrap()
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, Kind::Pdf);
    assert_eq!(
        hits[0].pdf_coverage(),
        Some(PdfCoverage::Extracted {
            page_count: 3,
            examined_pages: 3,
            text_pages: 2,
            truncated: false
        })
    );
    let pages = store.indexed_pdf_pages(&hits[0]).unwrap();
    assert_eq!(
        pages.iter().map(|page| page.page).collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(pages[0].text.contains("Notes & exact evidence"));
    assert_eq!(pages[1].text, "Rotated evidence");
    assert!(store.confirm(&hits[0], &cancel).is_ok());
    let unavailable = store
        .search_research_scope_page(&scope, "damaged-source", None, 1)
        .unwrap()
        .unwrap()
        .hits;
    assert_eq!(
        unavailable[0].pdf_coverage(),
        Some(PdfCoverage::Unavailable)
    );
    assert!(store.indexed_pdf_pages(&unavailable[0]).unwrap().is_empty());
    let incremental = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((incremental.reused, incremental.pdf_text_pages), (2, 2));
    assert!(store.indexed_pdf_pages(&hits[0]).is_err());

    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let pdf = store
        .search_research_scope_page(&scope, "evidence", None, 2)
        .unwrap()
        .unwrap()
        .hits
        .pop()
        .unwrap();
    fs::rename(
        root.path.join("reference.pdf"),
        root.path.join("revised-reference.pdf"),
    )
    .unwrap();
    let changes = ["reference.pdf", "revised-reference.pdf"].map(|name| IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: name.into(),
    });
    store
        .enqueue_research_files(&root, &changes, &cancel)
        .unwrap();
    assert!(store.indexed_pdf_pages(&pdf).is_err());
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );
    assert_eq!(
        store
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let new_hit = store
        .search_research_scope_page(&scope, "evidence", None, 2)
        .unwrap()
        .unwrap()
        .hits
        .pop()
        .unwrap();
    assert_eq!(new_hit.relative_path(), Path::new("revised-reference.pdf"));
    assert_eq!(store.indexed_pdf_pages(&new_hit).unwrap(), pages);
}
