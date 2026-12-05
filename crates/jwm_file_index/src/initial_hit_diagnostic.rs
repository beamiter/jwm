//! A test-only measurement of when a checked match is first encountered.
//! These receipts never publish incomplete rows or grant permission to open them.
use super::*;
use jwm_file_core::{DirectoryHandle, validate_indexed_entry};
use std::cell::RefCell;
use std::time::Instant;

const EARLY: &str = "root-sentinel-search";
const LATE: &str = "deep-sentinel-search";
const MISS: &str = "no-such-sentinel-search";

struct Hit {
    path: PathBuf,
    item: FileIdentity,
    parent: FileIdentity,
    ordinal: usize,
    us: u128,
}
struct Probe {
    started: Instant,
    ordinal: usize,
    hits: [Vec<Hit>; 2],
}

thread_local! {
    static ACTIVE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

pub(super) fn inspect(entry: &IndexEntry<'_>) {
    ACTIVE.with_borrow_mut(|slot| {
        let Some(p) = slot else { return };
        p.ordinal += 1;
        if entry.kind != FileKind::Regular {
            return;
        }
        let Some(name) = entry.relative.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let i = match name {
            "root-sentinel-search-a.txt" | "root-sentinel-search-b.txt" => 0,
            "deep-sentinel-search-a.txt" | "deep-sentinel-search-b.txt" => 1,
            _ => return,
        };
        p.hits[i].push(Hit {
            path: entry.relative.to_owned(),
            item: entry.identity,
            parent: entry.parent_identity,
            ordinal: p.ordinal,
            us: p.started.elapsed().as_micros(),
        });
    });
}

#[test]
#[ignore = "component diagnostic requiring a disposable exact 100k corpus"]
fn measure_checked_hit_encounter_before_complete_scope() {
    let root = PathBuf::from(std::env::var_os("JWM_HIT_DIAGNOSTIC_ROOT").unwrap());
    let mode = std::env::var("JWM_HIT_DIAGNOSTIC_MODE").unwrap();
    let cancel = Cancellation::default();
    let identity = DirectoryHandle::open(&root).unwrap().identity();
    let options = WalkOptions {
        entries: 160_000,
        directories: 8_192,
        depth: 48,
        show_hidden: false,
    };
    let mut watch = IndexWatchSet::new().unwrap();
    if mode == "calibrate" {
        let mut latest = Vec::<PathBuf>::new();
        let summary =
            visit_watched_local_index(&root, identity, options, &cancel, &mut watch, |entry| {
                if entry.kind == FileKind::Regular && entry.relative.starts_with("dataset") {
                    let parent = entry.relative.parent().unwrap();
                    if latest.last().is_none_or(|old| old != parent) {
                        if latest.len() == 2 {
                            latest.remove(0);
                        }
                        latest.push(parent.to_owned());
                    }
                }
            })
            .unwrap();
        assert_eq!(summary.observed_names, 106_006);
        assert!(!summary.incomplete && !watch.unavailable());
        assert_eq!(latest.len(), 2);
        println!(
            "hit-calibration {} {}",
            latest[0].display(),
            latest[1].display()
        );
        return;
    }
    let started = Instant::now();
    ACTIVE.with_borrow_mut(|a| {
        *a = Some(Probe {
            started,
            ordinal: 0,
            hits: [Vec::new(), Vec::new()],
        })
    });
    let mut index_scope = None;
    let summary = match mode.as_str() {
        "watched" => {
            visit_watched_local_index(&root, identity, options, &cancel, &mut watch, |entry| {
                inspect(&entry)
            })
            .unwrap()
        }
        "staged" => {
            let mut idx = NameIndex::memory_deferred_trigrams().unwrap();
            let base = idx.register(1, &root, identity).unwrap();
            let (scope, summary) = idx
                .rebuild_watched(1, base, options, &cancel, &mut watch)
                .unwrap();
            assert!(!idx.trigrams_ready());
            index_scope = Some((idx, scope));
            summary
        }
        _ => panic!("expected calibrate, watched or staged"),
    };
    let complete_us = started.elapsed().as_micros();
    let p = ACTIVE.with_borrow_mut(|a| a.take()).unwrap();
    assert!(summary.observed_names == 106_010 && summary.read_directories == 6_007);
    assert!(!summary.incomplete && !watch.unavailable() && summary.excluded_mounts == 0);
    assert_eq!(p.ordinal, summary.observed_names);
    assert_eq!(p.hits[0].len(), 2);
    assert_eq!(p.hits[1].len(), 2);
    assert!(p.hits[0][1].ordinal <= 4);
    assert!(p.hits[1][0].ordinal > p.ordinal * 9 / 10);
    for (label, hits) in [("early", &p.hits[0]), ("deep", &p.hits[1])] {
        for hit in hits {
            validate_indexed_entry(
                &root,
                identity,
                &hit.path,
                hit.parent,
                hit.item,
                FileKind::Regular,
                &cancel,
            )
            .unwrap();
            let suffix = if hit
                .path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("-a.txt")
            {
                "a"
            } else {
                "b"
            };
            let wanted = format!("fixture identity {label}-{suffix}\n");
            assert_eq!(
                std::fs::read(root.join(&hit.path)).unwrap(),
                wanted.as_bytes()
            );
            println!(
                "hit-encounter mode={mode} class={label} ordinal={} seen_us={} path={}",
                hit.ordinal,
                hit.us,
                hit.path.display()
            );
        }
    }
    if let Some((idx, scope)) = index_scope {
        for (label, word, expected) in [
            ("early", EARLY, &p.hits[0][..]),
            ("deep", LATE, &p.hits[1][..]),
            ("miss", MISS, &[][..]),
        ] {
            let begin = Instant::now();
            let page = idx.search_page(1, scope, word, None).unwrap();
            let elapsed = begin.elapsed().as_micros();
            assert!(page.next.is_none());
            let mut bytes: Vec<_> = expected
                .iter()
                .map(|h| h.path.as_os_str().as_bytes().to_vec())
                .collect();
            bytes.sort();
            assert_eq!(page.paths, bytes);
            for (raw, item) in page.paths.iter().zip(page.items.iter()) {
                assert!(
                    expected
                        .iter()
                        .any(|hit| hit.path.as_os_str().as_bytes() == raw
                            && hit.item == item.identity
                            && hit.parent == item.parent_identity)
                );
            }
            println!(
                "hit-query mode={mode} class={label} count={} query_us={elapsed}",
                page.paths.len()
            );
        }
    }
    println!(
        "hit-complete mode={mode} names={} directories={} complete_us={complete_us}",
        summary.observed_names, summary.read_directories
    );
}
