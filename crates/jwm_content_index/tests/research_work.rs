#![cfg(target_os = "linux")]

use jwm_content_index::{ResearchWork, Root, Store};
use jwm_file_core::{Cancellation, FileIdentity, IndexChildKey};
use std::{
    ffi::OsString,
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
        let directory =
            std::env::temp_dir().join(format!("jwm-research-work-{}-{nonce}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn root(&self) -> Root {
        let path = self.0.join("files");
        fs::create_dir(&path).unwrap();
        Root {
            identity: identity(&path),
            path,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = path.metadata().unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn key(root: &Root, name: impl Into<OsString>) -> IndexChildKey {
    IndexChildKey {
        directory: PathBuf::new(),
        directory_identity: root.identity,
        name: name.into(),
    }
}

#[test]
fn resumes_checkpoints_and_publishes_only_the_latest_verified_file_work() {
    const NOTE: &str = "0123456789abcdef0123456789abcdef";
    let fixture = Fixture::new();
    let root = fixture.root();
    let catalog = fixture.0.join("catalog");
    let markdown = root.path.join("article.md");
    let removed = root.path.join("removed.txt");
    let note = format!("[[id:{NOTE}|笔记]]");
    fs::write(&markdown, format!("original edition\n{note}")).unwrap();
    fs::write(&removed, "unrelated item to delete\n").unwrap();
    fs::write(root.path.join("stable.txt"), "stable indexed result\n").unwrap();
    let mut store = Store::at(&catalog).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    assert!(!store.research_pending(&root).unwrap());
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let original = store.scope_at(&root.path).unwrap().unwrap();
    let original_hit = store
        .search_research_scope_page(&original, "original edition", None, 2)
        .unwrap()
        .unwrap()
        .hits
        .pop()
        .unwrap();
    assert_eq!(
        store
            .research_references(&original, Some(NOTE), &[], 2)
            .unwrap()
            .unwrap()
            .len(),
        1,
    );
    fs::write(&markdown, format!("first attempted edition\n{note}")).unwrap();
    let article = key(&root, "article.md");
    assert_eq!(
        store
            .enqueue_research_files(&root, &[article.clone(), article.clone()], &cancel)
            .unwrap(),
        1,
    );
    assert!(store.research_pending(&root).unwrap());
    assert!(
        store
            .search_research_scope_page(&original, "original edition", None, 2)
            .unwrap()
            .is_none()
    );
    assert!(store.confirm(&original_hit, &cancel).is_err());
    let hidden = store.scope_at(&root.path).unwrap().unwrap();
    assert!(
        store
            .search_research_scope_page(&hidden, "original edition", None, 2)
            .unwrap()
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(
        store
            .research_references(&hidden, Some(NOTE), &[], 2)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );
    drop(store);

    let mut store = Store::open_existing(&catalog).unwrap().unwrap();
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Idle
    );
    assert!(
        store
            .publish_research_files(&root, &cancel, || Err("lost grant".into()))
            .is_err()
    );
    assert_eq!(store.scope_at(&root.path).unwrap().as_ref(), Some(&hidden));
    assert!(store.research_pending(&root).unwrap());
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Idle
    );

    // A write after extraction must never publish an old ready checkpoint. A
    // missed watcher event can be recovered from live evidence at this boundary.
    fs::write(&markdown, "changed without a new event\n").unwrap();
    assert_eq!(
        store
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Advanced
    );
    assert_eq!(store.scope_at(&root.path).unwrap().as_ref(), Some(&hidden));
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Advanced
    );

    // A newer event coalesces the same path and removes the previous checkpoint.
    fs::write(&markdown, format!("latest research edition\n{note}")).unwrap();
    let mut writer = Store::open_existing(&catalog).unwrap().unwrap();
    writer
        .enqueue_research_files(&root, std::slice::from_ref(&article), &cancel)
        .unwrap();
    assert_eq!(
        store
            .publish_research_files(&root, &cancel, || Ok(()))
            .unwrap(),
        ResearchWork::Idle
    );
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
    let latest = store.scope_at(&root.path).unwrap().unwrap();
    assert_ne!(latest, hidden);
    assert!(!store.research_pending(&root).unwrap());
    for (query, count) in [
        ("latest research edition", 1),
        ("changed without", 0),
        ("first attempted edition", 0),
    ] {
        assert_eq!(
            store
                .search_research_scope_page(&latest, query, None, 2)
                .unwrap()
                .unwrap()
                .hits
                .len(),
            count,
        );
    }
    assert_eq!(
        store
            .research_references(&latest, Some(NOTE), &[], 2)
            .unwrap()
            .unwrap()[0]
            .hit
            .relative_path(),
        Path::new("article.md"),
    );

    let raw = OsString::from_vec(b"renamed-\xff.md".to_vec());
    fs::rename(&markdown, root.path.join(&raw)).unwrap();
    fs::remove_file(removed).unwrap();
    assert_eq!(
        store
            .enqueue_research_files(
                &root,
                &[article, key(&root, &raw), key(&root, "removed.txt")],
                &cancel,
            )
            .unwrap(),
        3,
    );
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
    let renamed = store.scope_at(&root.path).unwrap().unwrap();
    let all = store
        .search_research_scope_page(&renamed, "", None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(
        all.hits
            .iter()
            .map(|hit| hit.relative_path())
            .collect::<Vec<_>>(),
        [Path::new(&raw), Path::new("stable.txt")],
    );
    let references = store
        .research_references(&renamed, Some(NOTE), &[], 2)
        .unwrap()
        .unwrap();
    assert_eq!(references[0].hit.relative_path(), Path::new(&raw));
    assert!(store.confirm(&references[0].hit, &cancel).is_ok());

    fs::remove_file(root.path.join(&raw)).unwrap();
    fs::create_dir(root.path.join(&raw)).unwrap();
    store
        .enqueue_research_files(&root, &[key(&root, &raw)], &cancel)
        .unwrap();
    assert_eq!(
        store.checkpoint_research_files(&root, &cancel).unwrap(),
        ResearchWork::Reconcile
    );
    assert!(store.research_pending(&root).unwrap());
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    assert!(!store.research_pending(&root).unwrap());
    let rebuilt = store.scope_at(&root.path).unwrap().unwrap();
    let all = store
        .search_research_scope_page(&rebuilt, "", None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(all.hits.len(), 1);
    assert_eq!(all.hits[0].relative_path(), Path::new("stable.txt"));
}

#[test]
fn large_dirty_set_publishes_in_bounded_batches() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let mut store = Store::at(&fixture.0.join("catalog")).unwrap();
    let cancel = Cancellation::default();
    store.enable(&root).unwrap();
    store.rebuild_research(&root, &cancel, || Ok(())).unwrap();
    let keys: Vec<_> = (0..40)
        .map(|id| {
            let name = format!("source-{id:02}.txt");
            fs::write(root.path.join(&name), "batched example\n").unwrap();
            key(&root, name)
        })
        .collect();
    assert_eq!(
        store.enqueue_research_files(&root, &keys, &cancel).unwrap(),
        40
    );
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
    assert!(store.research_pending(&root).unwrap());
    let first = store.scope_at(&root.path).unwrap().unwrap();
    let visible = store
        .search_research_scope_page(&first, "batched example", None, 120)
        .unwrap()
        .unwrap();
    assert!((1..=32).contains(&visible.hits.len()));

    for _ in 0..keys.len() {
        if !store.research_pending(&root).unwrap() {
            break;
        }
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
    }
    assert!(!store.research_pending(&root).unwrap());
    let latest = store.scope_at(&root.path).unwrap().unwrap();
    assert_ne!(first, latest);
    let visible = store
        .search_research_scope_page(&latest, "batched example", None, 120)
        .unwrap()
        .unwrap();
    assert_eq!(visible.hits.len(), keys.len());
}
