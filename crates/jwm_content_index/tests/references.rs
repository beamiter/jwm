#![cfg(target_os = "linux")]

use jwm_content_index::{
    REFERENCE_SEARCH_LIMIT, REFERENCE_TARGET_LIMIT, ReferenceKind, Root, Store,
    TEXT_BODY_INDEX_BYTES,
};
use jwm_file_core::{Cancellation, FileIdentity};
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const NOTE: &str = "0123456789abcdef0123456789abcdef";
const EXCERPT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REPLACEMENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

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
            .join(format!("jwm-references-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn root(&self, name: &str) -> Root {
        let path = self.0.join(name);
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

fn excerpt(id: &str) -> String {
    format!("[来源](jwm-knowledge:excerpt/{id})")
}

#[test]
fn research_backfills_reuses_and_replaces_exact_reference_occurrences() {
    let fixture = Fixture::new();
    let root = fixture.root("sources");
    let foreign = fixture.root("foreign");
    let source = root.path.join("a.md");
    let raw = OsString::from_vec(b"\xff.MARKDOWN".to_vec());
    let first = excerpt(EXCERPT);
    let second = format!("[[id:{NOTE}|文档]]");
    let replacement = excerpt(REPLACEMENT);
    let original = format!(
        "文字\r\n\r\n{first} then {second} and {first}.\r\n\r\n\
         `{replacement}`\r\n\r\n> {replacement}\r\n\r\n~~~md\r\n{replacement}\r\n~~~\r\n",
    );
    fs::write(&source, &original).unwrap();
    fs::write(root.path.join(&raw), &first).unwrap();
    fs::write(root.path.join("text.txt"), &first).unwrap();
    fs::write(foreign.path.join("private.md"), &first).unwrap();
    let near_cutoff = format!(
        "{first}\n\n{} {replacement} trailing bytes\n{second}",
        "x".repeat(TEXT_BODY_INDEX_BYTES - first.len() - replacement.len() - 4),
    );
    fs::write(root.path.join("boundary.md"), &near_cutoff).unwrap();

    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    store.enable(&foreign).unwrap();
    store
        .rebuild_research(&foreign, &cancel, || Ok(()))
        .unwrap();
    store.rebuild_text(&root, &cancel, || Ok(())).unwrap();
    let legacy = store.scope_at(&root.path).unwrap().unwrap();
    assert!(
        store
            .research_references(&legacy, Some(NOTE), &[EXCERPT], 16)
            .unwrap()
            .is_none()
    );

    let backfill = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    // Both Markdown and plain-text name keys need their first research extraction.
    assert_eq!((backfill.indexed, backfill.reused), (4, 0));
    assert!(
        store
            .research_references(&legacy, Some(NOTE), &[EXCERPT], 16)
            .unwrap()
            .is_none()
    );
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let hits = store
        .research_references(&scope, Some(NOTE), &[EXCERPT, REPLACEMENT], 16)
        .unwrap()
        .unwrap();
    assert_eq!(hits.len(), 5);
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.hit.relative_path(), hit.kind, hit.id.as_str()))
            .collect::<Vec<_>>(),
        [
            (Path::new("a.md"), ReferenceKind::Excerpt, EXCERPT),
            (Path::new("a.md"), ReferenceKind::Note, NOTE),
            (Path::new("a.md"), ReferenceKind::Excerpt, EXCERPT),
            (Path::new("boundary.md"), ReferenceKind::Excerpt, EXCERPT),
            (Path::new(&raw), ReferenceKind::Excerpt, EXCERPT),
        ]
    );
    for (hit, expected) in hits.iter().zip([&first, &second, &first, &first, &first]) {
        let live = store.confirm(&hit.hit, &cancel).unwrap();
        let original = live.read_text(&cancel).unwrap();
        assert_eq!(&original.text[hit.range.clone()], expected);
    }
    assert_eq!(
        store
            .research_references(&scope, Some(NOTE), &[EXCERPT], 1)
            .unwrap()
            .unwrap()[0]
            .range,
        hits[0].range
    );
    assert_eq!(
        store
            .research_references(&scope, Some(NOTE), &[], REFERENCE_SEARCH_LIMIT)
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .research_references(&scope, None, &[EXCERPT; REFERENCE_TARGET_LIMIT], 16)
            .is_ok()
    );
    assert!(
        store
            .research_references(&scope, None, &[EXCERPT; REFERENCE_TARGET_LIMIT + 1], 16)
            .is_err()
    );
    assert!(
        store
            .research_references(&scope, Some("bad ID"), &[], 16)
            .is_err()
    );
    assert!(
        store
            .research_references(&scope, None, &[], 16)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let unchanged = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((unchanged.indexed, unchanged.reused), (4, 4));
    let unchanged_scope = store.scope_at(&root.path).unwrap().unwrap();
    let unchanged_hit = store
        .research_references(&unchanged_scope, None, &[EXCERPT], 1)
        .unwrap()
        .unwrap()
        .pop()
        .unwrap();
    fs::write(&source, &replacement).unwrap();
    fs::remove_file(root.path.join(&raw)).unwrap();
    assert!(
        store
            .rebuild_research(&root, &cancel, || Err("publication cancelled".into()))
            .is_err()
    );
    assert_eq!(
        store
            .research_references(&unchanged_scope, Some(NOTE), &[EXCERPT, REPLACEMENT], 16)
            .unwrap()
            .unwrap()
            .len(),
        5
    );
    assert!(store.confirm(&unchanged_hit.hit, &cancel).is_err());
    let updated = store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert_eq!((updated.indexed, updated.reused), (3, 2));
    let scope = store.scope_at(&root.path).unwrap().unwrap();
    let hits = store
        .research_references(&scope, Some(NOTE), &[EXCERPT, REPLACEMENT], 16)
        .unwrap()
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].id, REPLACEMENT);
    assert_eq!(hits[1].id, EXCERPT);
    assert_eq!(hits[1].hit.relative_path(), Path::new("boundary.md"));

    fs::write(&source, "a new version without links").unwrap();
    store.rebuild_text(&root, &cancel, || Ok(())).unwrap();
    let ordinary_scope = store.scope_at(&root.path).unwrap().unwrap();
    assert!(
        store
            .research_references(&ordinary_scope, None, &[REPLACEMENT], 16)
            .unwrap()
            .is_none()
    );
    store.revoke(&root).unwrap();
    assert!(
        store
            .research_references(&ordinary_scope, None, &[EXCERPT], 16)
            .unwrap()
            .is_none()
    );

    let empty = fixture.root("empty");
    store.enable(&empty).unwrap();
    store.rebuild_research(&empty, &cancel, || Ok(())).unwrap();
    let empty_scope = store.scope_at(&empty.path).unwrap().unwrap();
    assert!(
        store
            .research_references(&empty_scope, Some(NOTE), &[EXCERPT], 16)
            .unwrap()
            .unwrap()
            .is_empty()
    );
}
