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

// Deliberately separate from the persistent index: these are lexical hints.
// The only returned rows come from newly resolved children, not from d_type.
struct CatalogHint {
    relative: PathBuf,
    folded: String,
    parent_identity: FileIdentity,
    kind: FileKind,
    observed_identity: Option<FileIdentity>,
}

struct HintBuilder {
    hints: Vec<CatalogHint>,
    bytes: usize,
    string_capacity: usize,
    max_bytes: usize,
    overflow: bool,
}

impl HintBuilder {
    fn record(
        &mut self,
        relative: &Path,
        parent_identity: FileIdentity,
        kind: FileKind,
        observed_identity: Option<FileIdentity>,
    ) {
        if self.overflow {
            return;
        }
        let relative = relative.to_owned();
        let folded = crate::display_native_name(relative.file_name().unwrap()).to_lowercase();
        let slot_size = std::mem::size_of::<CatalogHint>();
        let strings = self.string_capacity
            .saturating_add(relative.capacity())
            .saturating_add(folded.capacity());
        let available_slots = self.max_bytes.saturating_sub(strings) / slot_size;
        let needed = self.hints.len().saturating_add(1);
        if needed > available_slots || needed > MAX_ENTRIES || self.hints.capacity() > available_slots {
            self.overflow = true;
            return;
        }
        if self.hints.len() == self.hints.capacity() {
            let target = self.hints.capacity().saturating_mul(2).max(16)
                .min(available_slots).min(MAX_ENTRIES);
            if self.hints.try_reserve_exact(target - self.hints.len()).is_err() {
                self.overflow = true;
                return;
            }
        }
        // Charge unused backing slots and both owned string capacities, not
        // just live record sizes. This is a capacity bound, not process RSS.
        if self.hints.capacity() > available_slots {
            // Do not retain an unexpectedly oversized allocation until walk completion.
            self.hints = Vec::new();
            self.string_capacity = 0;
            self.bytes = 0;
            self.overflow = true;
            return;
        }
        self.string_capacity = strings;
        self.bytes = self.bytes.saturating_add(relative.as_os_str().len())
            .saturating_add(folded.len()).saturating_add(slot_size);
        self.hints.push(CatalogHint {
            relative,
            folded,
            parent_identity,
            kind,
            observed_identity,
        });
    }
}

#[test]
fn watched_hint_storage_charges_reserved_capacity_before_publishing() {
    let slot_size = std::mem::size_of::<CatalogHint>();
    let mut builder = HintBuilder {
        hints: Vec::new(), bytes: 0, string_capacity: 0,
        max_bytes: slot_size * 12, overflow: false,
    };
    let parent = FileIdentity { device: 1, inode: 2 };
    for i in 0..50 {
        let path = PathBuf::from(format!("root/机房-{i:03}-same-name.txt"));
        builder.record(&path, parent, FileKind::Regular, None);
        if builder.overflow { break; }
        assert!(builder.hints.capacity() * slot_size + builder.string_capacity <= builder.max_bytes);
    }
    assert!(builder.overflow && !builder.hints.is_empty() && builder.hints.len() < 12);
}

#[test]
fn watched_hint_storage_fits_canonical_hundred_thousand_names() {
    let mut builder = HintBuilder {
        hints: Vec::new(), bytes: 0, string_capacity: 0,
        max_bytes: 32 * 1024 * 1024, overflow: false,
    };
    let directory = FileIdentity { device: 1, inode: 2 };
    for i in 0..100_000 {
        let path = PathBuf::from(format!("dataset/group-{:03}/section-{:02}/entry-{i:05}.txt",
            i / 100, i / 20 % 5));
        builder.record(&path, directory, FileKind::Regular, None);
    }
    assert!(!builder.overflow);
    assert_eq!(builder.hints.len(), 100_000);
    let allocated = builder.hints.capacity() * std::mem::size_of::<CatalogHint>() + builder.string_capacity;
    assert!(builder.bytes < allocated && allocated <= builder.max_bytes);
}

struct CatalogueMatch {
    owner: u64,
    query_epoch: u64,
    checked: CheckedName,
    kind: FileKind,
    tier: u8,
    depth: usize,
}

#[derive(Clone, Copy)]
enum KindChoice {
    Any,
    Regular,
    Directory,
}

impl KindChoice {
    fn accepts(self, kind: FileKind) -> bool {
        match self {
            Self::Any => true,
            Self::Regular => kind == FileKind::Regular,
            Self::Directory => kind == FileKind::Directory,
        }
    }
}

#[derive(Clone, Copy)]
enum OrderChoice {
    Path,
    Relevance,
}

struct WatchedHints {
    owner: u64,
    query_epoch: u64,
    root: PathBuf,
    identity: FileIdentity,
    mounts: Vec<u8>,
    watch: crate::IndexWatchSet,
    summary: WalkSummary,
    hints: Vec<CatalogHint>,
    logical_bytes: usize,
    invalidated: bool,
}

impl WatchedHints {
    fn build(
        root: &Path,
        identity: FileIdentity,
        options: WalkOptions,
        max_bytes: usize,
        cancel: &Cancellation,
        mut mount: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<Self, Unservable> {
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        let before = mount().ok_or(Unservable::Fallback)?;
        let mut watch = crate::IndexWatchSet::new().map_err(|_| Unservable::Fallback)?;
        let builder = RefCell::new(HintBuilder {
            hints: Vec::new(), bytes: 0, string_capacity: 0, max_bytes, overflow: false,
        });
        let summary = visit_watched_name_hints(
            root, identity, options, cancel, &mut watch,
            |entry| builder.borrow_mut().record(
                entry.relative, entry.parent_identity, entry.kind, Some(entry.identity),
            ),
            |name, parent| builder.borrow_mut().record(name, parent, FileKind::Regular, None),
        );
        let mut builder = builder.into_inner();
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        let summary = summary.map_err(|_| Unservable::Fallback)?;
        if builder.overflow
            || mount().as_ref() != Some(&before)
            || !accepts_unchanged_watch(&mut watch, &summary)
            || check_index_root(root, identity).is_err()
        {
            return Err(Unservable::Fallback);
        }
        builder.hints.sort_unstable_by(|a, b| {
            a.relative
                .as_os_str()
                .as_bytes()
                .cmp(b.relative.as_os_str().as_bytes())
        });
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let owner = NEXT.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            owner,
            query_epoch: 0,
            root: root.to_owned(),
            identity,
            mounts: before,
            watch,
            summary,
            hints: builder.hints,
            logical_bytes: builder.bytes,
            invalidated: false,
        })
    }

    fn check_scope(
        &mut self,
        mount: &mut impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<(), Unservable> {
        if self.invalidated
            || mount().as_ref() != Some(&self.mounts)
            || !accepts_unchanged_watch(&mut self.watch, &self.summary)
            || check_index_root(&self.root, self.identity).is_err()
        {
            self.invalidated = true;
            return Err(Unservable::Invalidated);
        }
        Ok(())
    }

    fn query(
        &mut self,
        raw: &str,
        cancel: &Cancellation,
        mount: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<Vec<CatalogueMatch>, Unservable> {
        self.query_as(raw, KindChoice::Regular, OrderChoice::Path, cancel, mount)
    }

    fn query_as(
        &mut self,
        raw: &str,
        choice: KindChoice,
        order: OrderChoice,
        cancel: &Cancellation,
        mut mount: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<Vec<CatalogueMatch>, Unservable> {
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        if raw.is_empty() || raw.len() > 256 || raw.contains('\0') {
            return Err(Unservable::Fallback);
        }
        self.query_epoch = self
            .query_epoch
            .checked_add(1)
            .ok_or(Unservable::Fallback)?;
        self.check_scope(&mut mount)?;
        let term = crate::fold_display_query(raw);
        let mut found = Vec::with_capacity(ONE_PAGE);
        for hint in &self.hints {
            cancel.check().map_err(|_| Unservable::Cancelled)?;
            if !choice.accepts(hint.kind) || !crate::display_contains(&hint.folded, &term) {
                continue;
            }
            if found.len() == ONE_PAGE {
                return Err(Unservable::Fallback);
            }
            let key = IndexChildKey {
                directory: hint.relative.parent().unwrap().to_owned(),
                directory_identity: hint.parent_identity,
                name: hint.relative.file_name().unwrap().to_owned(),
            };
            let live = observe_index_child(&self.root, self.identity, &key, cancel);
            let item = match live {
                Ok(IndexChildState::Present { kind, identity })
                    if kind == hint.kind
                        && hint.observed_identity.is_none_or(|old| old == identity) =>
                {
                    identity
                }
                Err(ListError::Cancelled) => return Err(Unservable::Cancelled),
                _ => {
                    self.invalidated = true;
                    return Err(Unservable::Invalidated);
                }
            };
            found.push(CatalogueMatch {
                owner: self.owner,
                query_epoch: self.query_epoch,
                kind: hint.kind,
                tier: if hint.folded == term {
                    0
                } else if hint.folded.starts_with(&term) {
                    1
                } else {
                    2
                },
                depth: key.directory.components().count(),
                checked: CheckedName {
                    relative: hint.relative.clone(),
                    item,
                    parent: key.directory_identity,
                },
            });
        }
        self.check_scope(&mut mount)?;
        if matches!(order, OrderChoice::Relevance) {
            found.sort_unstable_by(|a, b| {
                (a.tier, a.depth, a.checked.relative.as_os_str().as_bytes()).cmp(&(
                    b.tier,
                    b.depth,
                    b.checked.relative.as_os_str().as_bytes(),
                ))
            });
        }
        Ok(found)
    }

    // Select exact names from the complete watched snapshot, but resolve
    // identity only for the bounded page. The 51st row decides continuation.
    #[cfg(feature = "files-hint-validation")]
    fn query_page(
        &mut self,
        raw: &str,
        kind: Option<FileKind>,
        relevance: bool,
        after: Option<&HintPageMarker>,
        cancel: &Cancellation,
        mut mounts: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<HintProbePage, Unservable> {
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        if raw.is_empty() || raw.len() > 256 || raw.contains('\0') {
            return Err(Unservable::Fallback);
        }
        if after.is_some_and(|cursor| {
            cursor.owner != self.owner
                || cursor.raw != raw
                || cursor.kind != kind
                || cursor.relevance != relevance
        }) {
            return Err(Unservable::Invalidated);
        }
        let choice = match kind {
            None => KindChoice::Any,
            Some(FileKind::Regular) => KindChoice::Regular,
            Some(FileKind::Directory) => KindChoice::Directory,
            _ => return Err(Unservable::Fallback),
        };
        self.query_epoch = self
            .query_epoch
            .checked_add(1)
            .ok_or(Unservable::Fallback)?;
        self.check_scope(&mut mounts)?;
        let term = crate::fold_display_query(raw);
        let mut ranks = std::collections::BinaryHeap::with_capacity(ONE_PAGE + 1);
        let start = if !relevance {
            after.map_or(0, |cursor| {
                self.hints.partition_point(|hint| {
                    hint.relative.as_os_str().as_bytes() <= cursor.path.as_slice()
                })
            })
        } else {
            0
        };
        for (slot, hint) in self.hints.iter().enumerate().skip(start) {
            cancel.check().map_err(|_| Unservable::Cancelled)?;
            if !choice.accepts(hint.kind) || !crate::display_contains(&hint.folded, &term) {
                continue;
            }
            let path = hint.relative.as_os_str().as_bytes();
            let tier = if !relevance || hint.folded == term {
                0
            } else if hint.folded.starts_with(&term) {
                1
            } else {
                2
            };
            let depth = if relevance {
                hint.relative.components().count() - 1
            } else {
                0
            };
            if after.is_some_and(|cursor| {
                (tier, depth, path) <= (cursor.tier, cursor.depth, cursor.path.as_slice())
            }) {
                continue;
            }
            let key = (tier, depth, path, slot);
            if ranks.len() < ONE_PAGE + 1 {
                ranks.push(key);
            } else if key < *ranks.peek().expect("lookahead heap populated") {
                *ranks.peek_mut().expect("lookahead heap populated") = key;
            }
            if !relevance && ranks.len() > ONE_PAGE {
                break;
            }
        }
        // Release borrows into the catalogue before checking its mutable watch.
        let mut sorted = ranks.into_sorted_vec();
        let more = sorted.len() > ONE_PAGE;
        // Lookahead is also checked; it contributes no exposed result or token.
        let mut rows = Vec::with_capacity(sorted.len().min(ONE_PAGE));
        for (ordinal, (_, _, path, index)) in sorted.iter().enumerate() {
            cancel.check().map_err(|_| Unservable::Cancelled)?;
            let hint = &self.hints[*index];
            let key = IndexChildKey {
                directory: hint.relative.parent().expect("non-root entry").to_owned(),
                directory_identity: hint.parent_identity,
                name: hint
                    .relative
                    .file_name()
                    .expect("entry basename")
                    .to_owned(),
            };
            let item = match observe_index_child(&self.root, self.identity, &key, cancel) {
                Ok(IndexChildState::Present { kind, identity })
                    if kind == hint.kind
                        && hint.observed_identity.is_none_or(|old| old == identity) =>
                {
                    identity
                }
                Err(ListError::Cancelled) => return Err(Unservable::Cancelled),
                _ => {
                    self.invalidated = true;
                    return Err(Unservable::Invalidated);
                }
            };
            if ordinal < ONE_PAGE {
                let activatable = match hint.kind {
                    kind @ (FileKind::Regular | FileKind::Directory) => Some(kind),
                    _ => None,
                };
                rows.push(((path.to_vec(), item, hint.parent_identity), activatable));
            }
        }
        sorted.truncate(ONE_PAGE);
        let next = more.then(|| {
            let (tier, depth, path, _) = *sorted.last().expect("lookahead requires a full page");
            HintPageMarker {
                owner: self.owner,
                raw: raw.to_owned(),
                kind,
                relevance,
                tier,
                depth,
                path: path.to_vec(),
            }
        });
        self.check_scope(&mut mounts)?;
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        Ok(HintProbePage { rows, next })
    }

    fn validate_selected(
        &mut self,
        receipt: &CatalogueMatch,
        cancel: &Cancellation,
        mut mount: impl FnMut() -> Option<Vec<u8>>,
    ) -> Result<(), Unservable> {
        cancel.check().map_err(|_| Unservable::Cancelled)?;
        if receipt.owner != self.owner || receipt.query_epoch != self.query_epoch {
            return Err(Unservable::Invalidated);
        }
        if !matches!(receipt.kind, FileKind::Regular | FileKind::Directory) {
            return Err(Unservable::Fallback);
        }
        let hit = &receipt.checked;
        self.check_scope(&mut mount)?;
        match validate_indexed_entry(
            &self.root,
            self.identity,
            &hit.relative,
            hit.parent,
            hit.item,
            receipt.kind,
            cancel,
        ) {
            Ok(()) => self.check_scope(&mut mount),
            Err(ListError::Cancelled) => Err(Unservable::Cancelled),
            Err(_) => {
                self.invalidated = true;
                Err(Unservable::Invalidated)
            }
        }
    }
}

#[test]
fn hint_catalogue_is_candidate_only_and_invalidates_on_directory_change() {
    let root = Scratch::new();
    let target = root.0.join("selected.txt");
    std::fs::write(&target, b"original").unwrap();
    std::fs::write(root.0.join("other.txt"), b"other").unwrap();
    let id = DirectoryHandle::open(&root.0).unwrap().identity();
    let cancel = Cancellation::default();
    let mount = || Some(b"epoch".to_vec());
    assert!(matches!(
        WatchedHints::build(&root.0, id, supported_test_options(), 1, &cancel, mount),
        Err(Unservable::Fallback)
    ));
    let mut c = WatchedHints::build(
        &root.0,
        id,
        supported_test_options(),
        32 * 1024 * 1024,
        &cancel,
        mount,
    )
    .unwrap();
    assert_eq!(c.hints.len(), 2);
    let a = c.query("selected", &cancel, mount).unwrap();
    assert_eq!(a.len(), 1);
    c.validate_selected(&a[0], &cancel, mount).unwrap();
    assert!(c.query("absent", &cancel, mount).unwrap().is_empty());
    assert_eq!(
        c.validate_selected(&a[0], &cancel, mount),
        Err(Unservable::Invalidated)
    );
    let b = c.query("selected", &cancel, mount).unwrap();
    std::fs::rename(&target, root.0.join("old-original.txt")).unwrap();
    std::fs::write(&target, b"replacement").unwrap();
    assert_eq!(
        c.validate_selected(&b[0], &cancel, mount),
        Err(Unservable::Invalidated)
    );
    assert!(matches!(
        c.query("other", &cancel, mount),
        Err(Unservable::Invalidated)
    ));
}

#[test]
#[ignore = "requires a disposable canonical 100k fixture"]
fn hint_catalogue_same_scope_repeated_selective_receipts() {
    let root = PathBuf::from(std::env::var_os("JWM_PREFILTER_FIXTURE").unwrap());
    let id = DirectoryHandle::open_without_symlinks(&root)
        .unwrap()
        .identity();
    let cancel = Cancellation::default();
    let t = Instant::now();
    let mut c = WatchedHints::build(
        &root,
        id,
        supported_test_options(),
        32 * 1024 * 1024,
        &cancel,
        linux_mount_witness,
    )
    .unwrap();
    let build = t.elapsed().as_micros();
    assert_eq!(c.hints.len(), 106_006);
    let mut receipts: Vec<(PathBuf, FileIdentity, FileIdentity)> = Vec::new();
    for (label, query) in [
        ("first", "机房交接"),
        ("repeat", "机房交接.txt"),
        ("miss", "absent-sentinel-test"),
        ("dense", "entry-"),
    ] {
        let t = Instant::now();
        let result = c.query(query, &cancel, linux_mount_witness);
        let elapsed = t.elapsed().as_micros();
        if label == "dense" {
            assert!(matches!(result, Err(Unservable::Fallback)));
            println!("hint-catalogue phase=dense fallback=true lookup_us={elapsed}");
            continue;
        }
        let rows = result.unwrap();
        if label == "miss" {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows.len(), 2);
            for (row, (path, body)) in rows.iter().zip([
                (
                    "projects/alpha/records/机房交接.txt",
                    b"alpha-proof-4701\n".as_slice(),
                ),
                (
                    "projects/beta/records/机房交接.txt",
                    b"beta-proof-7193\n".as_slice(),
                ),
            ]) {
                assert_eq!(row.checked.relative, Path::new(path));
                c.validate_selected(row, &cancel, linux_mount_witness)
                    .unwrap();
                assert_eq!(
                    &std::fs::read(root.join(&row.checked.relative)).unwrap(),
                    body
                );
            }
            let observed: Vec<_> = rows
                .iter()
                .map(|r| (r.checked.relative.clone(), r.checked.item, r.checked.parent))
                .collect();
            if label == "first" {
                receipts = observed
            } else {
                assert_eq!(observed, receipts)
            }
        }
        println!(
            "hint-catalogue phase={label} matched={} lookup_us={elapsed}",
            rows.len()
        );
    }
    println!(
        "hint-catalogue names={} logical_bytes={} build_us={build}",
        c.hints.len(),
        c.logical_bytes
    );
}

#[test]
fn catalogue_preserves_typed_ranked_visible_and_escaped_paths() {
    let root = Scratch::new();
    for path in ["report", "elsewhere"] {
        std::fs::create_dir(root.0.join(path)).unwrap();
    }
    for path in [
        "archive-report.txt",
        "report-top.txt",
        "elsewhere/report",
        ".report-hidden",
    ] {
        std::fs::write(root.0.join(path), b"test").unwrap();
    }
    std::os::unix::fs::symlink("elsewhere/report", root.0.join("report-link")).unwrap();
    std::fs::write(root.0.join(OsStr::from_bytes(b"item-\x80")), b"native").unwrap();
    std::fs::write(root.0.join("item-\\x80"), b"literal").unwrap();
    let id = DirectoryHandle::open(&root.0).unwrap().identity();
    let cancel = Cancellation::default();
    let mount = || Some(b"epoch".to_vec());
    let mut c = WatchedHints::build(
        &root.0,
        id,
        supported_test_options(),
        32 * 1024 * 1024,
        &cancel,
        mount,
    )
    .unwrap();
    let paths = |r: &[CatalogueMatch]| {
        r.iter()
            .map(|m| m.checked.relative.clone())
            .collect::<Vec<_>>()
    };
    let ranked = c
        .query_as(
            "report",
            KindChoice::Any,
            OrderChoice::Relevance,
            &cancel,
            mount,
        )
        .unwrap();
    assert_eq!(
        paths(&ranked),
        [
            "report",
            "elsewhere/report",
            "report-link",
            "report-top.txt",
            "archive-report.txt"
        ]
        .map(PathBuf::from)
    );
    assert_eq!(ranked[2].kind, FileKind::Symlink);
    assert_eq!(
        c.validate_selected(&ranked[2], &cancel, mount),
        Err(Unservable::Fallback)
    );
    let dirs = c
        .query_as(
            "report",
            KindChoice::Directory,
            OrderChoice::Path,
            &cancel,
            mount,
        )
        .unwrap();
    assert_eq!(paths(&dirs), [PathBuf::from("report")]);
    c.validate_selected(&dirs[0], &cancel, mount).unwrap();
    let files = c
        .query_as(
            "report",
            KindChoice::Regular,
            OrderChoice::Path,
            &cancel,
            mount,
        )
        .unwrap();
    assert_eq!(
        paths(&files),
        ["archive-report.txt", "elsewhere/report", "report-top.txt"].map(PathBuf::from)
    );
    let escaped = c.query(r"\x80", &cancel, mount).unwrap();
    assert_eq!(
        paths(&escaped),
        [PathBuf::from(OsStr::from_bytes(b"item-\x80"))]
    );
    let literal = c.query(r"\\x80", &cancel, mount).unwrap();
    assert_eq!(paths(&literal), [PathBuf::from("item-\\x80")]);
    drop(c);
    let mut hidden = WatchedHints::build(
        &root.0,
        id,
        WalkOptions {
            show_hidden: true,
            ..supported_test_options()
        },
        32 * 1024 * 1024,
        &cancel,
        mount,
    )
    .unwrap();
    let hidden = hidden.query("report-hidden", &cancel, mount).unwrap();
    assert_eq!(paths(&hidden), [PathBuf::from(".report-hidden")]);
}

// Validation-only cross-crate adapter. Ordinary Files release builds do
// not enable or expose it; it deliberately does not drive GTK.
#[cfg(feature = "files-hint-validation")]
pub type HintBenchWitness = (Vec<u8>, FileIdentity, FileIdentity);

#[cfg(feature = "files-hint-validation")]
pub struct HintBenchPhase {
    pub query_us: u128,
    pub witnesses: Vec<HintBenchWitness>,
}

#[cfg(feature = "files-hint-validation")]
pub struct HintBenchReport {
    pub build_us: u128,
    pub logical_bytes: usize,
    pub first: HintBenchPhase,
    pub repeat: HintBenchPhase,
}

#[cfg(feature = "files-hint-validation")]
pub fn benchmark_watched_hints(
    root: &Path,
    identity: FileIdentity,
    pause: std::time::Duration,
) -> HintBenchReport {
    let cancel = Cancellation::default();
    let t = Instant::now();
    let mut c = WatchedHints::build(
        root,
        identity,
        supported_test_options(),
        32 * 1024 * 1024,
        &cancel,
        linux_mount_witness,
    )
    .unwrap();
    let build_us = t.elapsed().as_micros();
    let mut phase = |q| {
        let t = Instant::now();
        let rows = c
            .query_as(
                q,
                KindChoice::Regular,
                OrderChoice::Path,
                &cancel,
                linux_mount_witness,
            )
            .unwrap();
        let query_us = t.elapsed().as_micros();
        assert_eq!(rows.len(), 2);
        HintBenchPhase {
            query_us,
            witnesses: rows
                .iter()
                .map(|receipt| {
                    c.validate_selected(receipt, &cancel, linux_mount_witness)
                        .unwrap();
                    let row = &receipt.checked;
                    (
                        row.relative.as_os_str().as_bytes().to_vec(),
                        row.item,
                        row.parent,
                    )
                })
                .collect(),
        }
    };
    let first = phase("机房交接");
    std::thread::sleep(pause);
    let repeat = phase("机房交接.txt");
    assert_eq!(first.witnesses, repeat.witnesses);
    HintBenchReport {
        build_us,
        logical_bytes: c.logical_bytes,
        first,
        repeat,
    }
}

/// Opaque cursor for the validation-only ranked/name catalogue.
#[cfg(feature = "files-hint-validation")]
#[derive(Clone, Debug)]
pub struct HintPageMarker {
    owner: u64,
    raw: String,
    kind: Option<FileKind>,
    relevance: bool,
    tier: u8,
    depth: usize,
    path: Vec<u8>,
}

#[cfg(feature = "files-hint-validation")]
#[derive(Debug)]
pub struct HintProbePage {
    pub rows: Vec<(HintBenchWitness, Option<FileKind>)>,
    pub next: Option<HintPageMarker>,
}

/// Opaque diagnostic handle; not a product query or a released API.
#[cfg(feature = "files-hint-validation")]
pub struct HintParityProbe {
    state: WatchedHints,
    mounts: Box<dyn FnMut() -> Option<Vec<u8>> + Send>,
}

#[cfg(feature = "files-hint-validation")]
#[derive(Debug, Eq, PartialEq)]
pub enum HintParityError {
    Fallback,
    Cancelled,
    Invalidated,
}

#[cfg(feature = "files-hint-validation")]
impl From<Unservable> for HintParityError {
    fn from(value: Unservable) -> Self {
        match value {
            Unservable::Fallback => Self::Fallback,
            Unservable::Cancelled => Self::Cancelled,
            Unservable::Invalidated => Self::Invalidated,
        }
    }
}

#[cfg(feature = "files-hint-validation")]
impl HintParityProbe {
    pub fn build(
        root: &Path,
        identity: FileIdentity,
        options: WalkOptions,
        cancel: &Cancellation,
    ) -> Result<Self, HintParityError> {
        Self::build_with_mounts(root, identity, options, cancel, linux_mount_witness)
    }

    pub fn build_with_mounts(
        root: &Path,
        identity: FileIdentity,
        options: WalkOptions,
        cancel: &Cancellation,
        mut mounts: impl FnMut() -> Option<Vec<u8>> + Send + 'static,
    ) -> Result<Self, HintParityError> {
        let state = WatchedHints::build(root, identity, options, 32 * 1024 * 1024, cancel, &mut mounts)?;
        Ok(Self { state, mounts: Box::new(mounts) })
    }

    pub fn generation(&self) -> u64 { self.state.owner }
    pub fn summary(&self) -> WalkSummary { self.state.summary }
    pub fn check_live(&mut self) -> Result<(), HintParityError> {
        Ok(self.state.check_scope(&mut self.mounts)?)
    }
    pub fn validate_member(&mut self, relative: &Path, parent: FileIdentity, item: FileIdentity,
        kind: FileKind, cancel: &Cancellation) -> Result<(), HintParityError> {
        cancel.check().map_err(|_| HintParityError::Cancelled)?;
        self.check_live()?;
        if !matches!(kind,FileKind::Regular|FileKind::Directory) { return Err(HintParityError::Fallback); }
        let raw=relative.as_os_str().as_bytes();
        let i=self.state.hints.binary_search_by(|h|h.relative.as_os_str().as_bytes().cmp(raw))
            .map_err(|_|HintParityError::Invalidated)?;
        let h=&self.state.hints[i];
        if h.kind!=kind || h.parent_identity!=parent || h.observed_identity.is_some_and(|id|id!=item) {
            return Err(HintParityError::Invalidated);
        }
        match validate_indexed_entry(&self.state.root,self.state.identity,relative,parent,item,kind,cancel) {
            Ok(())=>self.check_live(),
            Err(ListError::Cancelled)=>Err(HintParityError::Cancelled),
            Err(_)=>{self.state.invalidated=true; Err(HintParityError::Invalidated)}
        }
    }

    pub fn query_page(
        &mut self,
        literal: &str,
        kind: Option<FileKind>,
        relevance: bool,
        after: Option<&HintPageMarker>,
        cancel: &Cancellation,
    ) -> Result<HintProbePage, HintParityError> {
        Ok(self.state.query_page(literal, kind, relevance, after, cancel, &mut *self.mounts)?)
    }

    pub fn query(
        &mut self,
        literal: &str,
        kind: Option<FileKind>,
        relevance: bool,
        cancel: &Cancellation,
    ) -> Result<Vec<(HintBenchWitness, Option<FileKind>)>, HintParityError> {
        let kind = match kind {
            None => KindChoice::Any,
            Some(FileKind::Regular) => KindChoice::Regular,
            Some(FileKind::Directory) => KindChoice::Directory,
            _ => return Err(HintParityError::Fallback),
        };
        let order = if relevance {
            OrderChoice::Relevance
        } else {
            OrderChoice::Path
        };
        let rows = self
            .state
            .query_as(literal, kind, order, cancel, &mut *self.mounts)?;
        rows.iter()
            .map(|row| {
                let kind = match row.kind {
                    kind @ (FileKind::Regular | FileKind::Directory) => {
                        self.state.validate_selected(row, cancel, &mut *self.mounts)?;
                        Some(kind)
                    }
                    _ => {
                        match self.state.validate_selected(row, cancel, &mut *self.mounts) {
                            Err(Unservable::Fallback) => {}
                            Err(e) => return Err(e.into()),
                            Ok(()) => panic!("non-activatable hint unexpectedly validated"),
                        }
                        None
                    }
                };
                Ok((
                    (
                        row.checked.relative.as_os_str().as_bytes().to_vec(),
                        row.checked.item,
                        row.checked.parent,
                    ),
                    kind,
                ))
            })
            .collect()
    }
}
