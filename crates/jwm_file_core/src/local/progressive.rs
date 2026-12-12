//! Ordered presentation prefix for the primary browser. Names must all be known
//! before publishing: a directory added at the end of readdir can sort first.
use super::{read_entry, read_owned_entry};
use crate::{Cancellation, DirectoryHandle, FileEntry, FileKind, ListError};
use rustix::fs::FileType;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::{CStr, CString};
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use std::vec::IntoIter;

const PREFIX_ROWS: usize = 64;
const PREVIEW_THRESHOLD: usize = 512;
const SORT_RUN: usize = 1024;
static METADATA_HELPER: AtomicBool = AtomicBool::new(false);

struct HelperPermit<'a>(&'a AtomicBool);

impl<'a> HelperPermit<'a> {
    fn try_acquire(slot: &'a AtomicBool) -> Option<Self> {
        slot.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self(slot))
    }
}

impl Drop for HelperPermit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// Directory group, native name, optional index into DT_UNKNOWN observations.
// CString compares native bytes and can be passed directly to fstatat.
type SortKey = (bool, CString, Option<usize>);

pub(super) struct Names {
    runs: Vec<Vec<SortKey>>,
    count: usize,
    fallback: Vec<Option<FileEntry>>,
    fallback_stats: usize,
    trace_start: Option<Instant>,
}

impl Names {
    pub(super) fn new() -> Self {
        Self {
            runs: Vec::new(),
            count: 0,
            fallback: Vec::new(),
            fallback_stats: 0,
            trace_start: (std::env::var_os("JWM_FILE_LIST_TRACE").as_deref()
                == Some(std::ffi::OsStr::new("1")))
            .then(Instant::now),
        }
    }

    pub(super) fn push(
        &mut self,
        parent: &DirectoryHandle,
        path: &Path,
        name: &CStr,
        dtype: FileType,
    ) -> bool {
        let (is_dir, observed) = if dtype == FileType::Unknown {
            self.fallback_stats += 1;
            let Some(entry) = read_entry(parent, path, name) else {
                return false;
            };
            let is_dir = entry.kind == FileKind::Directory;
            let index = self.fallback.len();
            self.fallback.push(Some(entry));
            (is_dir, Some(index))
        } else {
            (dtype == FileType::Directory, None)
        };
        if self.count.is_multiple_of(SORT_RUN) {
            self.runs.push(Vec::new());
        }
        self.runs
            .last_mut()
            .unwrap()
            .push((!is_dir, name.to_owned(), observed));
        self.count += 1;
        true
    }

    pub(super) fn hydrate(
        mut self,
        parent: &DirectoryHandle,
        path: &Path,
        cancel: &Cancellation,
        skipped: &mut usize,
        publish: &mut dyn FnMut(Vec<FileEntry>),
    ) -> Result<Vec<FileEntry>, ListError> {
        let enumerated = self.count;
        let enumeration_end = self.trace_start.map(|_| Instant::now());
        let mut sorted = OrderedNames::new(self.runs, cancel)?;
        let sort_end = self.trace_start.map(|_| Instant::now());
        let mut merge_time = Duration::ZERO;
        let mut prefix_time = Duration::ZERO;
        let mut tail_time = Duration::ZERO;
        let mut prefix_rows = 0;
        let mut entries = Vec::with_capacity(enumerated);
        let mut batch = Vec::new();
        let mut helper = None;
        loop {
            cancel.check()?;
            // Pull only enough keys to fill the publishable prefix. After that
            // it is safe to amortize the merge and timing overhead in larger batches.
            let awaiting_prefix = prefix_rows == 0 && enumerated >= PREVIEW_THRESHOLD;
            let quota = if awaiting_prefix {
                PREFIX_ROWS - entries.len()
            } else if helper.is_some() {
                4096
            } else {
                256
            };
            let started = self.trace_start.map(|_| Instant::now());
            batch.extend(sorted.by_ref().take(quota));
            let merged = self.trace_start.map(|_| Instant::now());
            if let (Some(start), Some(end)) = (started, merged) {
                merge_time += end - start;
            }
            if batch.is_empty() {
                break;
            }
            if !awaiting_prefix && helper.is_some() && batch.len() >= 512 {
                let upper = Mutex::new(Some(batch.split_off(batch.len() / 2)));
                let ((mut a, missed_a), (mut b, missed_b)) = std::thread::scope(|scope| {
                    let peer = std::thread::Builder::new().spawn_scoped(scope, || {
                        let mut keys = upper.lock().expect("metadata work slot").take().unwrap();
                        hydrate_tail(parent, path, cancel, &mut keys)
                    });
                    let a = hydrate_tail(parent, path, cancel, &mut batch);
                    let b = match peer {
                        Ok(peer) => peer.join().map_err(|_| ListError::ReadDirectory {
                            path: path.to_owned(),
                            source: std::io::Error::other("directory metadata helper stopped"),
                        })?,
                        Err(_) => {
                            // A thread is optional. Retain the receipt and order
                            // by finishing the untouched second batch serially.
                            let mut keys =
                                upper.lock().expect("metadata work slot").take().unwrap();
                            hydrate_tail(parent, path, cancel, &mut keys)
                        }
                    };
                    Ok::<_, ListError>((a?, b?))
                })?;
                // Preserve the merged order independently of scheduling.
                entries.append(&mut a);
                entries.append(&mut b);
                *skipped += missed_a + missed_b;
            } else {
                for (non_directory, name, observed) in batch.drain(..) {
                    cancel.check()?;
                    let entry = match observed {
                        Some(index) => self.fallback[index].take(),
                        None => read_owned_entry(parent, path, name),
                    };
                    // A concurrent rename may change the directory group after readdir.
                    // Count the race, never publish a misordered row. A pre-armed watch
                    // schedules a fresh scan on change.
                    let Some(entry) =
                        entry.filter(|e| (e.kind != FileKind::Directory) == non_directory)
                    else {
                        *skipped += 1;
                        continue;
                    };
                    entries.push(entry);
                }
            }
            if let Some(merged) = merged {
                if awaiting_prefix {
                    prefix_time += merged.elapsed();
                } else {
                    tail_time += merged.elapsed();
                }
            }
            if awaiting_prefix && entries.len() == PREFIX_ROWS {
                prefix_rows = entries.len();
                check_route(parent, path)?;
                publish(entries.clone());
                // Keep the first paint unchanged and cap aggregate work across
                // tabs/windows. Unknown d_type takes the original serial path.
                if enumerated >= 32768
                    && self.fallback.is_empty()
                    && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 4)
                {
                    helper = HelperPermit::try_acquire(&METADATA_HELPER);
                }
                if self.trace_start.is_some() {
                    eprintln!("files-list-tail-two-worker active={}", helper.is_some());
                }
            }
        }
        cancel.check()?;
        check_route(parent, path)?;
        if let (Some(start), Some(enumerated_at), Some(sorted_at)) =
            (self.trace_start, enumeration_end, sort_end)
        {
            let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
            eprintln!(
                "files-list-scan enumerated={enumerated} fallback_stats={} enumerate_ms={:.3} sort_ms={:.3} merge_ms={:.3} prefix_metadata_ms={:.3} tail_metadata_ms={:.3} prefix_rows={prefix_rows} complete_rows={} skipped={}",
                self.fallback_stats,
                ms(start, enumerated_at),
                ms(enumerated_at, sorted_at),
                merge_time.as_secs_f64() * 1000.0,
                prefix_time.as_secs_f64() * 1000.0,
                tail_time.as_secs_f64() * 1000.0,
                entries.len(),
                *skipped,
            );
        }
        Ok(entries)
    }
}

fn hydrate_tail(
    parent: &DirectoryHandle,
    path: &Path,
    cancel: &Cancellation,
    keys: &mut Vec<SortKey>,
) -> Result<(Vec<FileEntry>, usize), ListError> {
    let mut out = Vec::with_capacity(keys.len());
    let mut missed = 0usize;
    for (non_directory, name, observed) in keys.drain(..) {
        cancel.check()?;
        debug_assert!(observed.is_none());
        let observed = read_owned_entry(parent, path, name)
            .filter(|e| (e.kind != FileKind::Directory) == non_directory);
        if let Some(entry) = observed {
            out.push(entry);
        } else {
            missed += 1;
        }
    }
    Ok((out, missed))
}

// Listing is descriptor-relative, but opening a visible ordinary file may later
// use its displayed path. Refuse to publish a snapshot from a replaced parent.
fn check_route(parent: &DirectoryHandle, path: &Path) -> Result<(), ListError> {
    let source = match DirectoryHandle::open(path) {
        Ok(current) if current.identity() == parent.identity() => return Ok(()),
        Ok(_) => std::io::Error::other("directory changed during listing"),
        Err(source) => source,
    };
    Err(ListError::ReadDirectory {
        path: path.to_owned(),
        source,
    })
}

// Bound the longest uninterrupted sort even on a directory with millions of
// names. Merge runs using the same (directory, raw bytes) key as each run.
enum OrderedNames {
    Single(IntoIter<SortKey>),
    Merge {
        runs: Vec<IntoIter<SortKey>>,
        heads: BinaryHeap<Reverse<(SortKey, usize)>>,
    },
}

impl OrderedNames {
    fn new(mut chunks: Vec<Vec<SortKey>>, cancel: &Cancellation) -> Result<Self, ListError> {
        cancel.check()?;
        if chunks.len() <= 1 {
            let mut names = chunks.pop().unwrap_or_default();
            names.sort_unstable();
            return Ok(Self::Single(names.into_iter()));
        }
        let mut runs = Vec::with_capacity(chunks.len());
        let mut heads = BinaryHeap::with_capacity(chunks.len());
        for mut run in chunks {
            cancel.check()?;
            run.sort_unstable();
            let mut run = run.into_iter();
            heads.push(Reverse((run.next().unwrap(), runs.len())));
            runs.push(run);
        }
        Ok(Self::Merge { runs, heads })
    }
}

impl Iterator for OrderedNames {
    type Item = SortKey;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(names) => names.next(),
            Self::Merge { runs, heads } => {
                let mut head = heads.peek_mut()?;
                let index = head.0.1;
                if let Some(next) = runs[index].next() {
                    // The successor stays in the same run. Replacing the root
                    // needs one reheapification instead of a pop followed by push.
                    Some(std::mem::replace(&mut head.0.0, next))
                } else {
                    let Reverse((name, _)) = std::collections::binary_heap::PeekMut::pop(head);
                    Some(name)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ListingFixture(std::path::PathBuf);

    impl ListingFixture {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("jwm-tail-scan-{}-{nonce}", std::process::id()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ListingFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.path());
        }
    }

    #[test]
    fn caps_metadata_helpers_and_releases_the_slot_on_exit() {
        let slot = AtomicBool::new(false);
        let permit = HelperPermit::try_acquire(&slot).unwrap();
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| HelperPermit::try_acquire(&slot).is_none())
                    .join()
                    .unwrap()
            );
        });
        drop(permit);
        assert!(HelperPermit::try_acquire(&slot).is_some());
        assert!(!slot.load(Ordering::Acquire));
    }

    #[test]
    fn merges_one_hundred_thousand_native_names_without_missing_any_row() {
        // A complete oracle for a reverse-created directory with multiple runs
        // and interleaved directory/file groups.
        let mut chunks = Vec::new();
        let mut keys = (0..100_000)
            .rev()
            .map(|n| (n % 17 != 0, CString::new(format!("{n:06}")).unwrap(), None));
        while keys.len() != 0 {
            chunks.push(keys.by_ref().take(SORT_RUN).collect());
        }
        let sorted: Vec<_> = OrderedNames::new(chunks, &Cancellation::default())
            .unwrap()
            .collect();
        let expected = (0..100_000)
            .step_by(17)
            .chain((0..100_000).filter(|n| n % 17 != 0));
        assert_eq!(sorted.len(), 100_000);
        for ((group, name, _), n) in sorted.into_iter().zip(expected) {
            assert_eq!(group, n % 17 != 0);
            assert_eq!(name.as_bytes(), format!("{n:06}").as_bytes());
        }
    }

    #[test]
    fn uneven_runs_preserve_native_keys_and_fallback_indices_through_exhaustion() {
        let key = |directory: bool, bytes: &[u8], fallback: Option<usize>| {
            (!directory, CString::new(bytes).unwrap(), fallback)
        };
        let chunks = vec![
            vec![key(false, b"same", Some(2))],
            vec![key(false, b"\xff", None), key(true, b"z", None)],
            vec![
                key(false, b"same", Some(1)),
                key(false, b"a", None),
                key(true, b"\x80", Some(0)),
                key(false, b"same", None),
                key(true, b"a", None),
            ],
        ];
        let mut expected: Vec<_> = chunks.iter().flatten().cloned().collect();
        expected.sort_unstable();
        let mut merged = OrderedNames::new(chunks, &Cancellation::default()).unwrap();
        for expected in expected {
            assert_eq!(merged.next(), Some(expected));
        }
        assert!(merged.next().is_none());
        assert!(merged.next().is_none());
        let mut empty = OrderedNames::new(Vec::new(), &Cancellation::default()).unwrap();
        assert!(empty.next().is_none());
    }

    #[test]
    fn tail_metadata_keeps_exact_order_and_refuses_cancellation() {
        use std::{fs, os::unix::fs::symlink};

        let fixture = ListingFixture::new();
        let path = fixture.path();
        let parent = DirectoryHandle::open(path).unwrap();
        fs::write(path.join("a"), b"a").unwrap();
        fs::create_dir(path.join("changed")).unwrap();
        symlink("a", path.join("link")).unwrap();
        fs::write(path.join("z"), b"z").unwrap();
        let key = |name: &str| (true, CString::new(name).unwrap(), None);
        let mut keys = vec![
            key("a"),
            key("changed"),
            key("link"),
            key("missing"),
            key("z"),
        ];
        let cancel = Cancellation::default();
        let (entries, skipped) = hydrate_tail(&parent, path, &cancel, &mut keys).unwrap();
        assert_eq!(skipped, 2, "missing entry and changed sort group");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "a");
        assert_eq!(entries[1].name, "link");
        assert_eq!(entries[1].kind, FileKind::Symlink);
        assert_eq!(entries[2].name, "z");
        assert!(entries.iter().all(|entry| entry.identity.is_some()));

        cancel.cancel();
        assert!(matches!(
            hydrate_tail(&parent, path, &cancel, &mut vec![key("a")]),
            Err(ListError::Cancelled)
        ));
    }

    #[test]
    fn replacement_of_listed_route_after_prefix_refuses_final_snapshot() {
        use std::fs;

        let fixture = ListingFixture::new();
        let path = fixture.path().join("source");
        fs::create_dir(&path).unwrap();
        let parent = DirectoryHandle::open(&path).unwrap();
        let mut names = Names::new();
        for i in 0..PREVIEW_THRESHOLD {
            let text = format!("{i:04}");
            fs::write(path.join(&text), b"source").unwrap();
            let name = CString::new(text).unwrap();
            assert!(names.push(&parent, &path, &name, FileType::RegularFile));
        }
        // Exercise the tail admission with a directory large enough for the
        // helper while keeping the filesystem fixture small. The full scan
        // will skip all of these synthetically enumerated but missing names.
        for i in PREVIEW_THRESHOLD..32_768 {
            let name = CString::new(format!("{i:05}-absent")).unwrap();
            assert!(names.push(&parent, &path, &name, FileType::RegularFile));
        }
        let mut painted = 0;
        let mut skipped = 0;
        let result = names.hydrate(
            &parent,
            &path,
            &Cancellation::default(),
            &mut skipped,
            &mut |rows| {
                painted = rows.len();
                fs::rename(&path, fixture.path().join("moved")).unwrap();
                fs::create_dir(&path).unwrap();
                fs::write(path.join("untouched"), b"replacement").unwrap();
            },
        );
        assert_eq!(painted, PREFIX_ROWS);
        assert_eq!(skipped, 32_768 - PREVIEW_THRESHOLD);
        assert!(
            matches!(result, Err(ListError::ReadDirectory { path: failed, .. }) if failed == path)
        );
        assert_eq!(fs::read(path.join("untouched")).unwrap(), b"replacement");
    }

    #[test]
    fn unknown_dirent_type_uses_the_nofollow_observation_for_sort_and_metadata() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-unknown-dirent-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let parent = DirectoryHandle::open(&path).unwrap();
        fs::create_dir(path.join("z")).unwrap();
        symlink("z", path.join("a")).unwrap();
        let mut names = Names::new();
        assert!(names.push(&parent, &path, c"a", FileType::Unknown));
        assert!(names.push(&parent, &path, c"z", FileType::Unknown));
        fs::remove_dir(path.join("z")).unwrap();
        fs::remove_file(path.join("a")).unwrap();
        let mut skipped = 0;
        let entries = names
            .hydrate(
                &parent,
                &path,
                &Cancellation::default(),
                &mut skipped,
                &mut |_| {
                    panic!("small directory unexpectedly emitted a provisional frame");
                },
            )
            .unwrap();
        fs::remove_dir(&path).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(entries[0].name, "z");
        assert_eq!(entries[0].kind, FileKind::Directory);
        assert_eq!(entries[1].name, "a");
        assert_eq!(entries[1].kind, FileKind::Symlink);
        assert!(entries.iter().all(|entry| entry.identity.is_some()));
    }
}
