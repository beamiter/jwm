#![cfg(target_os = "linux")]

use jwm_content_index::{
    Kind, MatchField, RankedResearchRequest, ResearchRank, ResearchWork, Root, Store,
};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey};
use std::{
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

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
fn research_relevance_ranks_exact_names_before_literal_path_and_body() {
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
    let fixture = Fixture::new();
    let root = fixture.root();
    let state = fixture.0.join("catalog");
    let path = root.path.join("tracked.md");
    fs::write(&path, "# Original name\n").unwrap();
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

    fs::write(&path, "# Current name\n").unwrap();
    let change = IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: path.file_name().unwrap().into(),
    };
    store
        .enqueue_research_files(&root, &[change], &cancel)
        .unwrap();
    let pending = store.scope_at(&root.path).unwrap().unwrap();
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
