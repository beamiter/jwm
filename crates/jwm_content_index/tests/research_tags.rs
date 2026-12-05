#![cfg(target_os = "linux")]

use jwm_content_index::{Kind, RESEARCH_TAG_SOURCE_BYTES, ResearchWork, Root, Scope, Store};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey, TEXT_PREVIEW_LIMIT};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    time::SystemTime,
};

const TERMS: &str = "needle with space";

struct Fixture {
    directory: PathBuf,
    root: Root,
}

impl Fixture {
    fn new() -> Self {
        let epoch = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-research-authored-tags-{}-{epoch}",
            std::process::id()
        ));
        let source = directory.join("source");
        fs::create_dir_all(&source).unwrap();
        let metadata = source.metadata().unwrap();
        let root = Root {
            path: source,
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        };
        Self { directory, root }
    }

    fn write(&self, name: &Path, text: &str) {
        fs::write(self.root.path.join(name), text).unwrap();
    }

    fn catalog(&self) -> Store {
        Store::at(&self.directory.join("catalog")).unwrap()
    }

    fn scope(&self, catalog: &Store) -> Scope {
        catalog.scope_at(&self.root.path).unwrap().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn tags(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn authored_tags_intersect_literal_queries_and_preserve_scope_order() {
    let fixture = Fixture::new();
    let early = Path::new("01-early.md");
    let late = Path::new(OsStr::from_bytes(b"05-late-\xff.markdown"));
    let fake = Path::new("04-example.md");
    let code = Path::new("03-example.rs");
    fixture.write(
        early,
        &format!("# Report\n\n{TERMS}\n<!-- jwm-tags: Work, 中文, İ -->\n"),
    );
    fixture.write(
        late,
        &format!(
            "# Report\n\n{TERMS}\n{}\n<!-- jwm-tags: Work, 中文 -->\n",
            "x".repeat(TEXT_PREVIEW_LIMIT + 32)
        ),
    );
    fixture.write(fake, &format!("# Syntax examples\n\n{TERMS}\n```md\n<!-- jwm-tags: Work, 中文 -->\n```\n<!-- jwm-tags: Workbench -->\n"));
    fixture.write(
        code,
        &format!("// {TERMS}\n<!-- jwm-tags: Work, 中文 -->\n"),
    );
    fixture.write(
        Path::new("06-build.log"),
        &format!("{TERMS}\n<!-- jwm-tags: Work, 中文 -->\n"),
    );
    fixture.write(
        Path::new("07-plain.txt"),
        &format!("{TERMS}\n<!-- jwm-tags: Work, 中文 -->\n"),
    );
    fixture.write(
        Path::new("08-oversized.md"),
        &format!(
            "{TERMS}\n<!-- jwm-tags: Work, 中文 -->\n{}",
            "x".repeat(RESEARCH_TAG_SOURCE_BYTES)
        ),
    );
    let outside = fixture.directory.join("outside.md");
    fs::write(&outside, "<!-- jwm-tags: Work, 中文 -->\n").unwrap();
    symlink(outside, fixture.root.path.join("02-alias.md")).unwrap();

    let requested = tags(&["WORK", "中文", "work"]);
    let mut catalog = fixture.catalog();
    let cancel = Cancellation::default();
    catalog.enable(&fixture.root).unwrap();
    catalog
        .rebuild_text(&fixture.root, &cancel, || Ok(()))
        .unwrap();
    let old = fixture.scope(&catalog);
    assert_eq!(catalog.research_tags_current(&old).unwrap(), Some(false));
    assert!(
        catalog
            .search_research_scope_page_with_tags(&old, TERMS, None, &requested, None, 2)
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .search_research_scope_page(&old, TERMS, None, 12)
            .unwrap()
            .unwrap()
            .hits
            .len()
            > 2
    );

    assert_eq!(
        catalog
            .rebuild_research(&fixture.root, &cancel, || Ok(()))
            .unwrap()
            .indexed,
        7
    );
    let scope = fixture.scope(&catalog);
    assert_eq!(catalog.research_tags_current(&scope).unwrap(), Some(true));
    assert_eq!(catalog.research_tags_current(&old).unwrap(), None);
    let first = catalog
        .search_research_scope_page_with_tags(
            &scope,
            "\"needle with space\"",
            Some(Kind::Note),
            &requested,
            None,
            1,
        )
        .unwrap()
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.hits[0].relative_path(), early);
    assert!(first.hits[0].is_markdown());
    let last = catalog
        .search_research_scope_page_with_tags(
            &scope,
            "\"needle with space\"",
            Some(Kind::Note),
            &requested,
            Some(early),
            1,
        )
        .unwrap()
        .unwrap();
    assert!(!last.has_more);
    assert_eq!(last.hits[0].relative_path(), late);

    let tag_only = catalog
        .search_research_scope_page_with_tags(&scope, "", None, &tags(&["İ"]), None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(tag_only.hits[0].relative_path(), early);
    assert_eq!(tag_only.hits.len(), 1);
    let none = catalog
        .search_research_scope_page_with_tags(&scope, "", Some(Kind::Code), &requested, None, 10)
        .unwrap()
        .unwrap();
    assert!(none.hits.is_empty());
    let candidates = catalog
        .search_research_scope_page_with_tag_candidates(
            &scope,
            TERMS,
            None,
            &requested,
            Some(early),
            2,
        )
        .unwrap()
        .unwrap();
    assert!(candidates.has_more);
    assert_eq!(candidates.hits[0].relative_path(), code);
    assert!(!candidates.hits[0].is_markdown());
    assert_eq!(candidates.hits[1].relative_path(), late);
    let candidates = catalog
        .search_research_scope_page_with_tag_candidates(&scope, "", None, &requested, None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(candidates.hits.len(), 5);
    assert_eq!(
        candidates
            .hits
            .iter()
            .filter(|hit| hit.is_markdown())
            .count(),
        2
    );

    let unchanged = catalog
        .rebuild_research(&fixture.root, &cancel, || Ok(()))
        .unwrap();
    assert_eq!(unchanged.reused, 7);
    let current = fixture.scope(&catalog);
    let reused = catalog
        .search_research_scope_page_with_tags(&current, "", None, &requested, None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(reused.hits.len(), 2);
}

#[test]
fn authored_tag_changes_survive_checkpoint_restart_and_hide_stale_hits() {
    let fixture = Fixture::new();
    let retired = Path::new("01-retired.md");
    let edited = Path::new("02-edited.md");
    let added = Path::new("03-added.md");
    fixture.write(retired, "# Title\n\n<!-- jwm-tags: current -->\n");
    fixture.write(edited, "# Title\n\n<!-- jwm-tags: current, before -->\n");
    fixture.write(added, "# Title\n\nNo tags yet.\n");
    let requested = tags(&["current"]);
    let cancel = Cancellation::default();
    let mut catalog = fixture.catalog();
    catalog.enable(&fixture.root).unwrap();
    catalog
        .rebuild_research(&fixture.root, &cancel, || Ok(()))
        .unwrap();
    let scope = fixture.scope(&catalog);
    let initial = catalog
        .search_research_scope_page_with_tags(&scope, "", None, &requested, None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(initial.hits.len(), 2);

    fs::remove_file(fixture.root.path.join(retired)).unwrap();
    fixture.write(edited, "# Title\n\n<!-- jwm-tags: after -->\n");
    fixture.write(added, "# Title\n\n<!-- jwm-tags: current -->\n");
    let keys = [retired, edited, added].map(|path| IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: fixture.root.identity,
        name: path.as_os_str().to_owned(),
    });
    catalog
        .enqueue_research_files(&fixture.root, &keys, &cancel)
        .unwrap();
    assert!(catalog.confirm(&initial.hits[1], &cancel).is_err());
    let pending = fixture.scope(&catalog);
    assert_eq!(catalog.research_tags_current(&pending).unwrap(), Some(true));
    assert!(
        catalog
            .search_research_scope_page_with_tags(&pending, "", None, &requested, None, 10)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );

    assert_eq!(
        catalog
            .checkpoint_research_files(&fixture.root, &cancel)
            .unwrap(),
        ResearchWork::Advanced
    );
    drop(catalog);
    let mut catalog = fixture.catalog();
    assert_eq!(
        catalog
            .publish_research_files(&fixture.root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    let published = fixture.scope(&catalog);
    let after = catalog
        .search_research_scope_page_with_tags(&published, "", None, &requested, None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(after.hits.len(), 1);
    assert_eq!(after.hits[0].relative_path(), added);
    let after_edit = catalog
        .search_research_scope_page_with_tags(&published, "", None, &tags(&["after"]), None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(after_edit.hits[0].relative_path(), edited);
    assert!(
        catalog
            .research_hit_at(&published, retired)
            .unwrap()
            .is_none()
    );
    catalog.revoke(&fixture.root).unwrap();
    assert_eq!(catalog.research_tags_current(&published).unwrap(), None);
}
