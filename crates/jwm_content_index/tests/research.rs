#![cfg(target_os = "linux")]

use jwm_content_index::{Kind, PdfCoverage, Root, SEARCH_RESULT_LIMIT, Store, research_terms};
use jwm_file_core::{Cancellation, FileIdentity};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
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
        (3, 1, 1, 0, 2)
    );
    let scope = store.scope_at(&root.path).unwrap().unwrap();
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
}
