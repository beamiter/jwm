//! Synthetic selective-query diagnostic. Skipped nonmatching regular d_type
//! hints are not validated metadata and this must not become a complete index.
use super::*;
use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

struct Prefilter {
    term: String,
    skipped: usize,
}
thread_local! {
    static ACTIVE: RefCell<Option<Prefilter>> = const { RefCell::new(None) };
    static BEFORE_NONMATCH: RefCell<Option<(std::ffi::OsString, Box<dyn FnOnce()>)>> = const { RefCell::new(None) };
}

fn matches_name(name: &OsStr, term: &str) -> bool {
    crate::display_contains(&crate::display_native_name(name).to_lowercase(), term)
}

pub(super) fn skip(hint: FileType, name: &OsStr) -> bool {
    if hint != FileType::RegularFile {
        return false;
    }
    let skipped = ACTIVE.with_borrow_mut(|slot| {
        if let Some(p) = slot
            && !matches_name(name, &p.term)
        {
            p.skipped += 1;
            return true;
        }
        false
    });
    if skipped {
        let hook = BEFORE_NONMATCH.with_borrow_mut(|slot| {
            if slot.as_ref().is_some_and(|(expected, _)| expected == name) {
                slot.take().map(|(_, action)| action)
            } else {
                None
            }
        });
        if let Some(action) = hook {
            action();
        }
    }
    skipped
}

#[test]
#[ignore = "requires exact disposable 100k fixture and text-only search markers"]
fn compare_selective_scan_with_and_without_name_prefilter() {
    let root = PathBuf::from(std::env::var_os("JWM_PREFILTER_FIXTURE").unwrap());
    let mode = std::env::var("JWM_PREFILTER_MODE").unwrap();
    let query = std::env::var("JWM_PREFILTER_QUERY").unwrap();
    let (term, expected): (&str, &[(&str, &str)]) = match query.as_str() {
        "sparse" => (
            "机房交接",
            &[
                ("projects/alpha/records/机房交接.txt", "alpha-proof-4701\n"),
                ("projects/beta/records/机房交接.txt", "beta-proof-7193\n"),
            ],
        ),
        "miss" => ("no-such-sentinel-search", &[]),
        _ => panic!("use sparse or miss"),
    };
    assert!(mode == "full" || mode == "prefilter");
    let options = WalkOptions {
        entries: 160_000,
        directories: 8_192,
        depth: 48,
        show_hidden: false,
    };
    let root_identity = DirectoryHandle::open_without_symlinks(&root)
        .unwrap()
        .identity();
    let cancel = Cancellation::default();
    let mut watch = crate::IndexWatchSet::new().unwrap();
    if mode == "prefilter" {
        ACTIVE.with_borrow_mut(|x| {
            *x = Some(Prefilter {
                term: term.to_owned(),
                skipped: 0,
            })
        });
    }
    let mut kept = Vec::new();
    let mut callbacks = 0;
    let t0 = Instant::now();
    let summary = visit_watched_local_index(
        &root,
        root_identity,
        options,
        &cancel,
        &mut watch,
        |entry| {
            callbacks += 1;
            if entry.kind == FileKind::Regular
                && matches_name(entry.relative.file_name().unwrap(), term)
            {
                kept.push((
                    entry.relative.to_owned(),
                    entry.identity,
                    entry.parent_identity,
                    t0.elapsed().as_micros(),
                ));
            }
        },
    )
    .unwrap();
    let done = t0.elapsed().as_micros();
    let skipped = ACTIVE.with_borrow_mut(|x| x.take().map_or(0, |p| p.skipped));
    assert!(!summary.incomplete && !watch.unavailable() && summary.excluded_mounts == 0);
    assert_eq!(summary.observed_names, 106_007);
    assert_eq!(summary.read_directories, 6_007);
    assert_eq!(callbacks + skipped, summary.observed_names);
    assert_eq!(kept.len(), expected.len());
    let first = kept.first().map_or(0, |hit| hit.3);
    let last = kept.last().map_or(0, |hit| hit.3);
    kept.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut signer = DefaultHasher::new();
    for ((path, item, parent, _), (wanted, payload)) in kept.iter().zip(expected.iter()) {
        assert_eq!(path, Path::new(wanted));
        validate_indexed_entry(
            &root,
            root_identity,
            path,
            *parent,
            *item,
            FileKind::Regular,
            &cancel,
        )
        .unwrap();
        let bytes = std::fs::read(root.join(path)).unwrap();
        assert_eq!(bytes, payload.as_bytes());
        path.hash(&mut signer);
        item.inode.hash(&mut signer);
        item.device.hash(&mut signer);
        parent.inode.hash(&mut signer);
        parent.device.hash(&mut signer);
        bytes.hash(&mut signer);
    }
    println!(
        "prefilter-scan mode={mode} case={query} names={} directories={} skipped_dtype_regular={skipped} first_us={first} last_us={last} complete_us={done} matched={} receipt={:016x}",
        summary.observed_names,
        summary.read_directories,
        kept.len(),
        signer.finish()
    );
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jwm-selective-query-race-{}-{ns}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn accepts_unchanged_watch(watch: &mut crate::IndexWatchSet, summary: &WalkSummary) -> bool {
    !summary.incomplete
        && !watch.unavailable()
        && matches!(watch.changes(), Ok(crate::IndexChanges::Directories(d)) if d.is_empty())
}

#[test]
fn regular_hint_replacement_cannot_pass_the_selection_snapshot_gate() {
    let root = Scratch::new();
    let unchanged = root.0.join("target-already.txt");
    let pivot = root.0.join("ordinary");
    std::fs::write(&unchanged, b"stable").unwrap();
    std::fs::write(&pivot, b"regular before the pass").unwrap();
    let id = DirectoryHandle::open_without_symlinks(&root.0)
        .unwrap()
        .identity();
    let cancel = Cancellation::default();
    let options = WalkOptions {
        entries: 32,
        directories: 8,
        depth: 4,
        show_hidden: false,
    };
    ACTIVE.with_borrow_mut(|slot| {
        *slot = Some(Prefilter {
            term: "target".into(),
            skipped: 0,
        })
    });
    BEFORE_NONMATCH.with_borrow_mut(|slot| {
        *slot = Some((
            "ordinary".into(),
            Box::new(move || {
                std::fs::remove_file(&pivot).unwrap();
                std::fs::create_dir(&pivot).unwrap();
                std::fs::write(pivot.join("target-new.txt"), b"new child").unwrap();
            }),
        ));
    });
    let scan = |watch: &mut crate::IndexWatchSet| {
        let mut seen = Vec::new();
        let summary = visit_watched_local_index(&root.0, id, options, &cancel, watch, |entry| {
            if entry.kind == FileKind::Regular
                && matches_name(entry.relative.file_name().unwrap(), "target")
            {
                seen.push(entry.relative.to_owned());
            }
        })
        .unwrap();
        seen.sort();
        (summary, seen)
    };
    let mut first_watch = crate::IndexWatchSet::new().unwrap();
    let (partial, stale_result) = scan(&mut first_watch);
    let was_modified = BEFORE_NONMATCH
        .with_borrow_mut(|slot| slot.take())
        .is_none();
    ACTIVE.with_borrow_mut(|slot| *slot = None);
    assert!(was_modified);
    assert_eq!(stale_result, [PathBuf::from("target-already.txt")]);
    assert!(!accepts_unchanged_watch(&mut first_watch, &partial));
    let mut retry_watch = crate::IndexWatchSet::new().unwrap();
    let (retry, complete) = scan(&mut retry_watch);
    assert!(accepts_unchanged_watch(&mut retry_watch, &retry));
    assert_eq!(
        complete,
        [
            PathBuf::from("ordinary/target-new.txt"),
            PathBuf::from("target-already.txt")
        ]
    );
}

#[test]
fn unknown_hint_and_candidate_kinds_never_skip_validation() {
    ACTIVE.with_borrow_mut(|slot| {
        *slot = Some(Prefilter {
            term: "find".into(),
            skipped: 0,
        })
    });
    let name = OsStr::new("unmatched");
    for hint in [
        FileType::from_raw_mode(0),
        FileType::Directory,
        FileType::Symlink,
    ] {
        assert!(!skip(hint, name));
    }
    assert!(!skip(FileType::RegularFile, OsStr::new("FIND-me")));
    assert!(skip(FileType::RegularFile, name));
    assert_eq!(
        ACTIVE.with_borrow_mut(|slot| slot.take().unwrap().skipped),
        1
    );
}

// This product-shape probe stays test-only. It is a snapshot of one exact
// regular-file query, not a persistent index or authorization to open by path.
const ONE_PAGE: usize = 50;
#[derive(Debug, PartialEq, Eq)]
enum Unservable {
    Fallback,
    Invalidated,
    Cancelled,
}

#[derive(Debug)]
struct CheckedName {
    relative: PathBuf,
    item: FileIdentity,
    parent: FileIdentity,
}

struct SelectiveSnapshot {
    root: PathBuf,
    identity: FileIdentity,
    mounts: Vec<u8>,
    watch: crate::IndexWatchSet,
    summary: WalkSummary,
    hits: Vec<CheckedName>,
    invalidated: bool,
}

struct FilterLease;

impl FilterLease {
    fn arm(term: String) -> Self {
        ACTIVE.with_borrow_mut(|slot| {
            assert!(slot.is_none(), "nested synthetic scan");
            *slot = Some(Prefilter { term, skipped: 0 });
        });
        Self
    }
}

impl Drop for FilterLease {
    fn drop(&mut self) {
        ACTIVE.with_borrow_mut(|slot| *slot = None);
    }
}

fn expose_single_query(
    root: &Path,
    identity: FileIdentity,
    raw_query: &str,
    options: WalkOptions,
    cancel: &Cancellation,
    mut mount_witness: impl FnMut() -> Option<Vec<u8>>,
) -> Result<SelectiveSnapshot, Unservable> {
    cancel.check().map_err(|_| Unservable::Cancelled)?;
    if raw_query.is_empty() || raw_query.len() > 256 || raw_query.contains('\0') {
        return Err(Unservable::Fallback);
    }
    let term = crate::fold_display_query(raw_query);
    let before = mount_witness().ok_or(Unservable::Fallback)?;
    let mut watch = crate::IndexWatchSet::new().map_err(|_| Unservable::Fallback)?;
    let mut hits = Vec::with_capacity(ONE_PAGE);
    let mut overflow = false;
    let filter = FilterLease::arm(term.clone());
    let result = visit_watched_local_index(root, identity, options, cancel, &mut watch, |entry| {
        if entry.kind == FileKind::Regular
            && matches_name(entry.relative.file_name().unwrap(), &term)
        {
            if hits.len() == ONE_PAGE {
                overflow = true;
                return;
            }
            hits.push(CheckedName {
                relative: entry.relative.to_owned(),
                item: entry.identity,
                parent: entry.parent_identity,
            });
        }
    });
    drop(filter);
    cancel.check().map_err(|_| Unservable::Cancelled)?;
    let summary = result.map_err(|_| Unservable::Fallback)?;
    if overflow
        || mount_witness().as_ref() != Some(&before)
        || !accepts_unchanged_watch(&mut watch, &summary)
        || check_index_root(root, identity).is_err()
    {
        return Err(Unservable::Fallback);
    }
    hits.sort_unstable_by(|a, b| {
        a.relative
            .as_os_str()
            .as_bytes()
            .cmp(b.relative.as_os_str().as_bytes())
    });
    for hit in &hits {
        if let Err(error) = validate_indexed_entry(
            root,
            identity,
            &hit.relative,
            hit.parent,
            hit.item,
            FileKind::Regular,
            cancel,
        ) {
            return Err(if matches!(error, ListError::Cancelled) {
                Unservable::Cancelled
            } else {
                Unservable::Fallback
            });
        }
    }
    // Recheck after the last witness, so an event drained earlier cannot be
    // silently forgotten while converting observations to selectable paths.
    cancel.check().map_err(|_| Unservable::Cancelled)?;
    if mount_witness().as_ref() != Some(&before)
        || !accepts_unchanged_watch(&mut watch, &summary)
        || check_index_root(root, identity).is_err()
    {
        return Err(Unservable::Fallback);
    }
    Ok(SelectiveSnapshot {
        root: root.to_owned(),
        identity,
        mounts: before,
        watch,
        summary,
        hits,
        invalidated: false,
    })
}

impl SelectiveSnapshot {
    fn validate_selection(
        &mut self,
        selected: &Path,
        cancel: &Cancellation,
        mut mount_witness: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<(), Unservable> {
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        if self.invalidated
            || mount_witness().as_ref() != Some(&self.mounts)
            || !accepts_unchanged_watch(&mut self.watch, &self.summary)
        {
            self.invalidated = true;
            return Err(Unservable::Invalidated);
        }
        let hit = self
            .hits
            .iter()
            .find(|h| h.relative == selected)
            .ok_or(Unservable::Invalidated)?;
        if let Err(error) = validate_indexed_entry(
            &self.root,
            self.identity,
            &hit.relative,
            hit.parent,
            hit.item,
            FileKind::Regular,
            cancel,
        ) {
            if matches!(error, ListError::Cancelled) {
                return Err(Unservable::Cancelled);
            }
            self.invalidated = true;
            return Err(Unservable::Invalidated);
        }
        if mount_witness().as_ref() != Some(&self.mounts)
            || !accepts_unchanged_watch(&mut self.watch, &self.summary)
        {
            self.invalidated = true;
            return Err(Unservable::Invalidated);
        }
        cancel.check().map_err(|_| Unservable::Cancelled)
    }
}

fn linux_mount_witness() -> Option<Vec<u8>> {
    use std::io::Read;
    const MAX: u64 = 2 * 1024 * 1024;
    let mut data = Vec::new();
    std::fs::File::open("/proc/self/mountinfo")
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut data)
        .ok()?;
    (!data.is_empty() && data.len() <= MAX as usize).then_some(data)
}

fn supported_test_options() -> WalkOptions {
    WalkOptions {
        entries: 160_000,
        directories: 8_192,
        depth: 48,
        show_hidden: false,
    }
}

#[test]
fn one_shot_snapshot_refuses_uncertain_mounts_and_incomplete_budgets() {
    let root = Scratch::new();
    std::fs::write(root.0.join("note-one.txt"), b"one").unwrap();
    std::fs::write(root.0.join("note-two.txt"), b"two").unwrap();
    let id = DirectoryHandle::open(&root.0).unwrap().identity();
    let cancel = Cancellation::default();
    let stable = || Some(b"epoch".to_vec());
    let mut changed = 0;
    let mount_changed = expose_single_query(
        &root.0,
        id,
        "absent",
        supported_test_options(),
        &cancel,
        || {
            changed += 1;
            Some(vec![changed])
        },
    );
    assert!(matches!(mount_changed, Err(Unservable::Fallback)));
    assert!(matches!(
        expose_single_query(
            &root.0,
            id,
            "absent",
            supported_test_options(),
            &cancel,
            || None
        ),
        Err(Unservable::Fallback)
    ));
    let tiny = WalkOptions {
        entries: 1,
        ..supported_test_options()
    };
    assert!(matches!(
        expose_single_query(&root.0, id, "absent", tiny, &cancel, stable),
        Err(Unservable::Fallback)
    ));
    let empty = expose_single_query(
        &root.0,
        id,
        "absent",
        supported_test_options(),
        &cancel,
        stable,
    )
    .unwrap();
    assert!(empty.hits.is_empty());
    for i in 0..=ONE_PAGE {
        std::fs::write(root.0.join(format!("dense-{i}.txt")), b"dense").unwrap();
    }
    assert!(matches!(
        expose_single_query(
            &root.0,
            id,
            "dense",
            supported_test_options(),
            &cancel,
            stable
        ),
        Err(Unservable::Fallback)
    ));
    cancel.cancel();
    assert!(matches!(
        expose_single_query(
            &root.0,
            id,
            "note",
            supported_test_options(),
            &cancel,
            stable
        ),
        Err(Unservable::Cancelled)
    ));
    assert!(ACTIVE.with_borrow(|slot| slot.is_none()));
}

#[test]
fn one_shot_snapshot_keeps_file_identity_and_stays_invalid_after_change() {
    let root = Scratch::new();
    let one = root.0.join("selected.txt");
    std::fs::write(&one, b"original").unwrap();
    let id = DirectoryHandle::open(&root.0).unwrap().identity();
    let cancel = Cancellation::default();
    let mount = || Some(b"epoch".to_vec());
    let mut page = expose_single_query(
        &root.0,
        id,
        "selected",
        supported_test_options(),
        &cancel,
        mount,
    )
    .unwrap();
    assert_eq!(page.hits.len(), 1);
    page.validate_selection(Path::new("selected.txt"), &cancel, mount)
        .unwrap();
    std::fs::rename(&one, root.0.join("retained-original.txt")).unwrap();
    std::fs::write(&one, b"replacement").unwrap();
    for _ in 0..2 {
        assert_eq!(
            page.validate_selection(Path::new("selected.txt"), &cancel, mount),
            Err(Unservable::Invalidated)
        );
    }
    let mut fresh = expose_single_query(
        &root.0,
        id,
        "selected",
        supported_test_options(),
        &cancel,
        mount,
    )
    .unwrap();
    assert_ne!(fresh.hits[0].item, page.hits[0].item);
    fresh
        .validate_selection(Path::new("selected.txt"), &cancel, mount)
        .unwrap();
    assert_eq!(
        fresh.validate_selection(Path::new("selected.txt"), &cancel, || Some(
            b"other mount".to_vec()
        )),
        Err(Unservable::Invalidated)
    );
    assert_eq!(
        fresh.validate_selection(Path::new("selected.txt"), &cancel, mount),
        Err(Unservable::Invalidated)
    );
}

#[test]
#[ignore = "requires a disposable canonical 100k fixture"]
fn one_shot_real_mount_witness_and_sparse_unicode_results() {
    let root = PathBuf::from(std::env::var_os("JWM_PREFILTER_FIXTURE").unwrap());
    let id = DirectoryHandle::open_without_symlinks(&root)
        .unwrap()
        .identity();
    let cancel = Cancellation::default();
    let t = Instant::now();
    let mut snapshot = expose_single_query(
        &root,
        id,
        "机房交接",
        supported_test_options(),
        &cancel,
        linux_mount_witness,
    )
    .unwrap();
    let snapshot_us = t.elapsed().as_micros();
    assert_eq!(snapshot.summary.observed_names, 106_006);
    assert_eq!(snapshot.hits.len(), 2);
    for (path, body) in [
        (
            "projects/alpha/records/机房交接.txt",
            b"alpha-proof-4701\n".as_slice(),
        ),
        (
            "projects/beta/records/机房交接.txt",
            b"beta-proof-7193\n".as_slice(),
        ),
    ] {
        let t = Instant::now();
        snapshot
            .validate_selection(Path::new(path), &cancel, linux_mount_witness)
            .unwrap();
        let validate_us = t.elapsed().as_micros();
        assert_eq!(std::fs::read(root.join(path)).unwrap(), body);
        println!(
            "selective-snapshot exact={path} observed=106006 snapshot_us={snapshot_us} validate_us={validate_us}"
        );
    }
    drop(snapshot);
    let miss = expose_single_query(
        &root,
        id,
        "no-such-sentinel-search",
        supported_test_options(),
        &cancel,
        linux_mount_witness,
    )
    .unwrap();
    assert!(miss.hits.is_empty());
    println!("selective-snapshot stable-miss");
}
