#![cfg(target_os = "linux")]

use jwm_content_index::{
    Kind, RankedResearchRequest, ResearchRank, ResearchWork, Root, Store, TEXT_BODY_INDEX_BYTES,
};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let epoch = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-content-code-logs-{}-{epoch}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root(path: PathBuf) -> Root {
    let metadata = path.metadata().unwrap();
    Root {
        path,
        identity: FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
    }
}

#[test]
fn research_scans_and_checkpoints_keep_typed_code_and_log_hits_current() {
    const ID: &str = "0123456789abcdef0123456789abcdef";
    let fixture = Fixture::new();
    let path = fixture.0.join("source");
    fs::create_dir(&path).unwrap();
    let raw_code = Path::new(OsStr::from_bytes(b"10-\xff.rs"));
    let log = Path::new("01-build.LOG");
    let stage = "playlist-pos failed fast 短词";
    let reference = format!("[Source](jwm-knowledge:excerpt/{ID})");
    fs::write(path.join(log), format!("{stage}\r\n{reference}\r\n")).unwrap();
    let long_log = format!(
        "{stage}\n{}\nTAIL_OUTSIDE_BUDGET",
        "a".repeat(TEXT_BODY_INDEX_BYTES)
    );
    fs::write(path.join("02-worker.err"), long_log).unwrap();
    fs::write(path.join(raw_code), format!("# {stage}\n{reference}\n")).unwrap();
    fs::write(path.join("11-playlist.c"), format!("// {stage}\n")).unwrap();
    fs::write(path.join("notes.md"), format!("# Report\n\n{reference}\n")).unwrap();
    fs::write(path.join("binary.log"), b"playlist-pos\x00failed fast").unwrap();
    fs::create_dir(path.join(".git")).unwrap();
    fs::write(path.join(".git/hidden.log"), stage).unwrap();
    let root = root(path);
    let cancel = Cancellation::default();

    let mut ordinary = Store::at(&fixture.0.join("ordinary")).unwrap();
    ordinary.enable(&root).unwrap();
    assert_eq!(ordinary.rebuild(&root, &cancel).unwrap().indexed, 1);
    assert!(
        ordinary
            .search("playlist-pos", None)
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(Kind::of_path(Path::new("sample.ts")), Some(Kind::Video));
    assert_eq!(
        Kind::of_research_path(Path::new("sample.ts")),
        Some(Kind::Code)
    );
    assert_eq!(
        Kind::of_research_path(Path::new("CMakeLists.txt")),
        Some(Kind::Code)
    );

    let mut catalog = Store::at(&fixture.0.join("research")).unwrap();
    catalog.enable(&root).unwrap();
    let scan = catalog.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((scan.indexed, scan.skipped), (5, 1));
    assert_eq!(
        catalog
            .rebuild_research(&root, &cancel, || Ok(()))
            .unwrap()
            .reused,
        5
    );
    let scope = catalog.scope_at(&root.path).unwrap().unwrap();
    let mixed = catalog
        .search_research_scope_page(&scope, "playlist-pos", None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(
        mixed.hits.iter().map(|hit| hit.kind).collect::<Vec<_>>(),
        [Kind::Log, Kind::Log, Kind::Code, Kind::Code]
    );
    let code = catalog
        .search_research_scope_page_kind(&scope, "\"failed fast\"", Some(Kind::Code), None, 1)
        .unwrap()
        .unwrap();
    assert!(code.has_more);
    assert_eq!(code.hits[0].relative_path(), raw_code);
    assert_eq!(code.hits[0].detail, format!("# {stage}"));
    let next = catalog
        .search_research_scope_page_kind(
            &scope,
            "\"failed fast\"",
            Some(Kind::Code),
            Some(raw_code),
            1,
        )
        .unwrap()
        .unwrap();
    assert!(!next.has_more);
    assert_eq!(next.hits[0].relative_path(), Path::new("11-playlist.c"));
    let logs = catalog
        .search_research_scope_page_kind(&scope, "短词", Some(Kind::Log), None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(logs.hits.len(), 2);
    assert_eq!(logs.hits[0].title, "01-build.LOG");
    assert!(
        catalog
            .search_research_scope_page(&scope, "TAIL_OUTSIDE_BUDGET", None, 10)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(
        catalog
            .research_hit_at(&scope, raw_code)
            .unwrap()
            .unwrap()
            .kind,
        Kind::Code
    );
    assert_eq!(
        catalog
            .research_references(&scope, None, &[ID], 10)
            .unwrap()
            .unwrap()
            .len(),
        1
    );

    let prior = &code.hits[0];
    assert_eq!(
        catalog
            .confirm(prior, &cancel)
            .unwrap()
            .read_text(&cancel)
            .unwrap()
            .text,
        format!("# {stage}\n{reference}\n")
    );
    fs::write(root.path.join(raw_code), "verified updated checkpoint\n").unwrap();
    fs::remove_file(root.path.join(log)).unwrap();
    fs::write(root.path.join("stderr"), "fresh checkpoint log line\n").unwrap();
    let keys = [raw_code, log, Path::new("stderr")].map(|relative| IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: relative.as_os_str().to_owned(),
    });
    assert_eq!(
        catalog
            .enqueue_research_files(&root, &keys, &cancel)
            .unwrap(),
        3
    );
    assert!(catalog.confirm(prior, &cancel).is_err());
    let pending = catalog.scope_at(&root.path).unwrap().unwrap();
    assert!(
        catalog
            .research_hit_at(&pending, raw_code)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        catalog.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );
    assert_eq!(
        catalog
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    let published = catalog.scope_at(&root.path).unwrap().unwrap();
    let updated = catalog
        .search_research_scope_page(&published, "checkpoint", None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(
        updated.hits.iter().map(|hit| hit.kind).collect::<Vec<_>>(),
        [Kind::Code, Kind::Log]
    );
    assert!(catalog.research_hit_at(&published, log).unwrap().is_none());
    assert_eq!(
        catalog
            .research_hit_at(&published, Path::new("stderr"))
            .unwrap()
            .unwrap()
            .kind,
        Kind::Log
    );
}

fn assert_deep_engineering_body_coverage() {
    let fixture = Fixture::new();
    let path = fixture.0.join("source");
    fs::create_dir(&path).unwrap();
    let prefix = "engineering observation\n".repeat(12_000);
    for name in ["report.md", "worker.rs", "training.log"] {
        fs::write(
            path.join(name),
            format!("{prefix}\n深层证据 glacierfailure\n"),
        )
        .unwrap();
    }
    // The limit bisects a UTF-8 character. Keep the valid prefix and omit later text.
    let boundary = format!(
        "{} boundaryevidence{}中 outsidebodybudget",
        "x\n".repeat((TEXT_BODY_INDEX_BYTES - 64) / 2),
        " ".repeat(46)
    );
    assert_eq!(boundary.find('中'), Some(TEXT_BODY_INDEX_BYTES - 1));
    fs::write(path.join("bounded.txt"), boundary).unwrap();
    fs::write(
        path.join("incomplete.md"),
        format!(
            "# Incomplete{} continued title",
            " ".repeat(TEXT_BODY_INDEX_BYTES)
        ),
    )
    .unwrap();
    let root = root(path);
    let cancel = Cancellation::default();
    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    store.enable(&root).unwrap();
    let scan = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((scan.indexed, scan.skipped), (5, 0));
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    assert!(
        store
            .search_research_rank_page(
                &scope,
                RankedResearchRequest {
                    query: "incomplete",
                    kind: Some(Kind::Note),
                    tags: &[],
                    include_non_markdown: false,
                    rank: ResearchRank::ExactTitle,
                    after_relative: None,
                    limit: 10,
                }
            )
            .unwrap()
            .unwrap()
            .hits
            .is_empty(),
        "a truncated first line is not a complete authored title"
    );
    let deep = store
        .search_research_scope_page(&scope, "glacierfailure", None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(deep.hits.len(), 3);
    for hit in &deep.hits {
        let preview = store
            .confirm(hit, &cancel)
            .unwrap()
            .read_text(&cancel)
            .unwrap();
        assert!(preview.truncated);
        assert!(!preview.text.contains("glacierfailure"));
    }
    assert_eq!(
        store
            .search_research_scope_page(&scope, "深层证据", None, 10)
            .unwrap()
            .unwrap()
            .hits
            .len(),
        3
    );
    assert_eq!(
        store
            .search_research_scope_page(&scope, "boundaryevidence", None, 10)
            .unwrap()
            .unwrap()
            .hits
            .len(),
        1
    );
    assert!(
        store
            .search_research_scope_page(&scope, "outsidebodybudget", None, 10)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(
        store
            .rebuild_research(&root, &cancel, || Ok(()))
            .unwrap()
            .reused,
        5
    );
}

#[test]
fn research_expands_long_text_and_migrates_unchanged_legacy_rows_and_checkpoints() {
    // The catalog allows two concurrent extraction workers in this process.
    assert_deep_engineering_body_coverage();
    let fixture = Fixture::new();
    let path = fixture.0.join("source");
    fs::create_dir(&path).unwrap();
    let contents = format!(
        "# Report\n{}\ndeepmigrationtoken\n",
        "stable context\n".repeat(16_000)
    );
    fs::write(path.join("unchanged.md"), &contents).unwrap();
    let root = root(path);
    let cancel = Cancellation::default();
    let state = fixture.0.join("catalog");
    let mut store = Store::at(&state).unwrap();
    store.enable(&root).unwrap();
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let before = store.scope_at(&root.path).unwrap().unwrap();
    let version = store
        .research_hit_at(&before, Path::new("unchanged.md"))
        .unwrap()
        .unwrap()
        .version_key();
    drop(store);
    // Represent an already-published 64 KiB body without changing the source or version.
    let db = rusqlite::Connection::open(state.join("content.sqlite")).unwrap();
    db.execute("UPDATE docs SET folded=?", [&contents[..64 * 1024]])
        .unwrap();
    db.execute(
        "UPDATE research_relevance_roots SET extractor_version=1",
        [],
    )
    .unwrap();
    drop(db);
    let mut store = Store::at(&state).unwrap();
    let old = store.scope_at(&root.path).unwrap().unwrap();
    assert_eq!(store.research_relevance_current(&old).unwrap(), Some(false));
    assert!(
        store
            .search_research_scope_page(&old, "deepmigrationtoken", None, 10)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    let scan = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((scan.indexed, scan.reused), (1, 0));
    let current = store.scope_at(&root.path).unwrap().unwrap();
    let hits = store
        .search_research_scope_page(&current, "deepmigrationtoken", None, 10)
        .unwrap()
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].version_key(), version);
    assert!(store.confirm(&hits[0], &cancel).is_ok());

    let key = IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: "unchanged.md".into(),
    };
    store
        .enqueue_research_files(&root, &[key], &cancel)
        .unwrap();
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );
    drop(store);
    let db = rusqlite::Connection::open(state.join("content.sqlite")).unwrap();
    db.execute(
        "UPDATE research_ready SET extractor=5, folded=?",
        [&contents[..64 * 1024]],
    )
    .unwrap();
    drop(db);
    let mut store = Store::at(&state).unwrap();
    // Publication discards stale extraction and leaves the unchanged ticket available.
    assert_eq!(
        store
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    assert!(store.research_pending(&root).unwrap());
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
    assert!(!store.research_pending(&root).unwrap());
    let current = store.scope_at(&root.path).unwrap().unwrap();
    let hits = store
        .search_research_scope_page(&current, "deepmigrationtoken", None, 10)
        .unwrap()
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].version_key(), version);
}
