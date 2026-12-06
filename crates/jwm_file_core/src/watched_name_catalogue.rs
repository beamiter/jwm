//! Bounded, watched filename observations for the opt-in search backend.
//!
//! A name-only hint is never an inode identity or authority to activate it.
//! Pages validate constrained live observations, including the lookahead.
//! Callers supply a scoped mount witness and retain authority for final opens.

use crate::{
    Cancellation, FileIdentity, FileKind, ListError,
    index_walk::{
        IndexChildKey, IndexChildState, WalkOptions, WalkSummary, check_index_root,
        observe_index_child, validate_indexed_entry, visit_watched_name_hints,
    },
};
use std::{
    cell::RefCell,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CATALOGUE_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 160_000;
const ONE_PAGE: usize = 50;
const IDLE_MOUNT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Eq, PartialEq)]
pub enum WatchedNameError {
    Fallback,
    Cancelled,
    Invalidated,
}

#[derive(Clone, Debug)]
pub struct WatchedNameCursor {
    owner: u64,
    raw: String,
    kind: Option<FileKind>,
    relevance: bool,
    tier: u8,
    depth: usize,
    path: Vec<u8>,
}

#[derive(Debug)]
pub struct WatchedNameRow {
    pub raw_path: Vec<u8>,
    pub item_identity: FileIdentity,
    pub parent_identity: FileIdentity,
    pub activation_kind: Option<FileKind>,
}

#[derive(Debug)]
pub struct WatchedNamePage {
    pub rows: Vec<WatchedNameRow>,
    pub next: Option<WatchedNameCursor>,
}

fn accepts_unchanged_watch(watch: &mut crate::IndexWatchSet, summary: &WalkSummary) -> bool {
    !summary.incomplete
        && !watch.unavailable()
        && matches!(watch.changes(), Ok(crate::IndexChanges::Directories(d)) if d.is_empty())
}

struct CatalogHint {
    relative: PathBuf,
    folded: String,
    parent_identity: FileIdentity,
    kind: FileKind,
    observed_identity: Option<FileIdentity>,
}

struct HintBuilder {
    hints: Vec<CatalogHint>,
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
        let strings = self
            .string_capacity
            .saturating_add(relative.capacity())
            .saturating_add(folded.capacity());
        let available_slots = self.max_bytes.saturating_sub(strings) / slot_size;
        let needed = self.hints.len().saturating_add(1);
        if needed > available_slots
            || needed > MAX_ENTRIES
            || self.hints.capacity() > available_slots
        {
            self.overflow = true;
            return;
        }
        if self.hints.len() == self.hints.capacity() {
            let target = self
                .hints
                .capacity()
                .saturating_mul(2)
                .max(16)
                .min(available_slots)
                .min(MAX_ENTRIES);
            if self
                .hints
                .try_reserve_exact(target - self.hints.len())
                .is_err()
            {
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
            self.overflow = true;
            return;
        }
        self.string_capacity = strings;
        self.hints.push(CatalogHint {
            relative,
            folded,
            parent_identity,
            kind,
            observed_identity,
        });
    }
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

pub struct WatchedNameCatalogue {
    owner: u64,
    root: PathBuf,
    identity: FileIdentity,
    mounts: Vec<u8>,
    mount_reader: Box<dyn FnMut() -> Option<Vec<u8>> + Send>,
    next_idle_mount_check: Option<Instant>,
    watch: crate::IndexWatchSet,
    summary: WalkSummary,
    hints: Vec<CatalogHint>,
    invalidated: bool,
}

impl WatchedNameCatalogue {
    pub fn build(
        root: &Path,
        identity: FileIdentity,
        options: WalkOptions,
        cancel: &Cancellation,
        mut mount: impl FnMut() -> Option<Vec<u8>> + Send + 'static,
    ) -> Result<Self, WatchedNameError> {
        cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
        let before = mount().ok_or(WatchedNameError::Fallback)?;
        let mut watch = crate::IndexWatchSet::new().map_err(|_| WatchedNameError::Fallback)?;
        let builder = RefCell::new(HintBuilder {
            hints: Vec::new(),
            string_capacity: 0,
            max_bytes: CATALOGUE_BYTES,
            overflow: false,
        });
        let summary = visit_watched_name_hints(
            root,
            identity,
            options,
            cancel,
            &mut watch,
            |entry| {
                builder.borrow_mut().record(
                    entry.relative,
                    entry.parent_identity,
                    entry.kind,
                    Some(entry.identity),
                )
            },
            |name, parent| {
                builder
                    .borrow_mut()
                    .record(name, parent, FileKind::Regular, None)
            },
        );
        let mut builder = builder.into_inner();
        cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
        let summary = summary.map_err(|_| WatchedNameError::Fallback)?;
        if builder.overflow
            || mount().as_ref() != Some(&before)
            || !accepts_unchanged_watch(&mut watch, &summary)
            || check_index_root(root, identity).is_err()
        {
            return Err(WatchedNameError::Fallback);
        }
        builder.hints.sort_unstable_by(|a, b| {
            a.relative
                .as_os_str()
                .as_bytes()
                .cmp(b.relative.as_os_str().as_bytes())
        });
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = NEXT.load(Ordering::Relaxed);
        let owner = loop {
            let next = current.checked_add(1).ok_or(WatchedNameError::Fallback)?;
            match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(id) => break id,
                Err(observed) => current = observed,
            }
        };
        Ok(Self {
            owner,
            root: root.to_owned(),
            identity,
            mounts: before,
            mount_reader: Box::new(mount),
            next_idle_mount_check: None,
            watch,
            summary,
            hints: builder.hints,
            invalidated: false,
        })
    }

    pub fn generation(&self) -> u64 {
        self.owner
    }

    pub fn summary(&self) -> WalkSummary {
        self.summary
    }

    pub fn check_live(&mut self) -> Result<(), WatchedNameError> {
        self.check_observations(true)
    }

    /// Background heartbeat only; foreground pages and actions must call check_live.
    pub fn maintain(&mut self) -> Result<(), WatchedNameError> {
        self.maintain_at(Instant::now())
    }

    fn maintain_at(&mut self, now: Instant) -> Result<(), WatchedNameError> {
        let mount_due = self
            .next_idle_mount_check
            .is_none_or(|deadline| now >= deadline);
        self.check_observations(mount_due)?;
        if mount_due {
            self.next_idle_mount_check = Some(now + IDLE_MOUNT_INTERVAL);
        }
        Ok(())
    }

    fn check_observations(&mut self, read_mounts: bool) -> Result<(), WatchedNameError> {
        if self.invalidated
            || (read_mounts && (self.mount_reader)().as_ref() != Some(&self.mounts))
            || !accepts_unchanged_watch(&mut self.watch, &self.summary)
            || check_index_root(&self.root, self.identity).is_err()
        {
            self.invalidated = true;
            return Err(WatchedNameError::Invalidated);
        }
        Ok(())
    }

    // Select exact names from the complete watched snapshot, but resolve
    // identity only for the bounded page. The 51st row decides continuation.
    pub fn query_page(
        &mut self,
        raw: &str,
        kind: Option<FileKind>,
        relevance: bool,
        after: Option<&WatchedNameCursor>,
        cancel: &Cancellation,
    ) -> Result<WatchedNamePage, WatchedNameError> {
        cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
        if raw.is_empty() || raw.len() > 256 || raw.contains('\0') {
            return Err(WatchedNameError::Fallback);
        }
        if after.is_some_and(|cursor| {
            cursor.owner != self.owner
                || cursor.raw != raw
                || cursor.kind != kind
                || cursor.relevance != relevance
        }) {
            return Err(WatchedNameError::Invalidated);
        }
        let choice = match kind {
            None => KindChoice::Any,
            Some(FileKind::Regular) => KindChoice::Regular,
            Some(FileKind::Directory) => KindChoice::Directory,
            _ => return Err(WatchedNameError::Fallback),
        };
        self.check_live()?;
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
            cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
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
            cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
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
                Err(ListError::Cancelled) => return Err(WatchedNameError::Cancelled),
                _ => {
                    self.invalidated = true;
                    return Err(WatchedNameError::Invalidated);
                }
            };
            if ordinal < ONE_PAGE {
                let activatable = match hint.kind {
                    kind @ (FileKind::Regular | FileKind::Directory) => Some(kind),
                    _ => None,
                };
                rows.push(WatchedNameRow {
                    raw_path: path.to_vec(),
                    item_identity: item,
                    parent_identity: hint.parent_identity,
                    activation_kind: activatable,
                });
            }
        }
        sorted.truncate(ONE_PAGE);
        let next = more.then(|| {
            let (tier, depth, path, _) = *sorted.last().expect("lookahead requires a full page");
            WatchedNameCursor {
                owner: self.owner,
                raw: raw.to_owned(),
                kind,
                relevance,
                tier,
                depth,
                path: path.to_vec(),
            }
        });
        self.check_live()?;
        cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
        Ok(WatchedNamePage { rows, next })
    }

    pub fn validate_member(
        &mut self,
        relative: &Path,
        parent: FileIdentity,
        item: FileIdentity,
        kind: FileKind,
        cancel: &Cancellation,
    ) -> Result<(), WatchedNameError> {
        cancel.check().map_err(|_| WatchedNameError::Cancelled)?;
        self.check_live()?;
        if !matches!(kind, FileKind::Regular | FileKind::Directory) {
            return Err(WatchedNameError::Fallback);
        }
        let raw = relative.as_os_str().as_bytes();
        let i = self
            .hints
            .binary_search_by(|h| h.relative.as_os_str().as_bytes().cmp(raw))
            .map_err(|_| WatchedNameError::Invalidated)?;
        let h = &self.hints[i];
        if h.kind != kind
            || h.parent_identity != parent
            || h.observed_identity.is_some_and(|id| id != item)
        {
            return Err(WatchedNameError::Invalidated);
        }
        match validate_indexed_entry(
            &self.root,
            self.identity,
            relative,
            parent,
            item,
            kind,
            cancel,
        ) {
            Ok(()) => self.check_live(),
            Err(ListError::Cancelled) => Err(WatchedNameError::Cancelled),
            Err(_) => {
                self.invalidated = true;
                Err(WatchedNameError::Invalidated)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DirectoryHandle;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scoped_catalogue_pages_and_live_selection_keep_exact_identity() {
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-clean-catalogue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )));
        std::fs::create_dir(&root.0).unwrap();
        for i in 0..105 {
            std::fs::write(root.0.join(format!("entry-{i:03}.txt")), format!("row {i}")).unwrap();
        }
        let root_id = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        let topology = Arc::new(AtomicBool::new(true));
        let witness = {
            let topology = topology.clone();
            move || topology.load(Ordering::Acquire).then(|| b"scoped".to_vec())
        };
        let mut index = WatchedNameCatalogue::build(
            &root.0,
            root_id,
            WalkOptions {
                entries: 200,
                directories: 10,
                depth: 3,
                show_hidden: false,
            },
            &cancel,
            witness,
        )
        .unwrap();
        let one = index
            .query_page("entry", Some(FileKind::Regular), true, None, &cancel)
            .unwrap();
        assert_eq!(one.rows.len(), 50);
        let chosen = &one.rows[49];
        assert_eq!(chosen.raw_path, b"entry-049.txt");
        let cursor = one.next.as_ref().unwrap();
        let two = index
            .query_page(
                "entry",
                Some(FileKind::Regular),
                true,
                Some(cursor),
                &cancel,
            )
            .unwrap();
        assert_eq!(two.rows[0].raw_path, b"entry-050.txt");
        // A sibling search must not invalidate a still-live selected row.
        index
            .validate_member(
                Path::new("entry-049.txt"),
                chosen.parent_identity,
                chosen.item_identity,
                chosen.activation_kind.unwrap(),
                &cancel,
            )
            .unwrap();
        assert_eq!(
            std::fs::read(root.0.join("entry-049.txt")).unwrap(),
            b"row 49"
        );
        assert_eq!(
            index
                .query_page(
                    "different term",
                    Some(FileKind::Regular),
                    true,
                    Some(cursor),
                    &cancel
                )
                .unwrap_err(),
            WatchedNameError::Invalidated
        );
        assert!(index.check_live().is_ok());
        topology.store(false, Ordering::Release);
        assert_eq!(
            index
                .query_page("missing", None, false, None, &cancel)
                .unwrap_err(),
            WatchedNameError::Invalidated
        );
        topology.store(true, Ordering::Release);
        assert_eq!(index.check_live(), Err(WatchedNameError::Invalidated));
    }

    #[test]
    fn idle_mount_cadence_never_defers_foreground_or_watch_invalidation() {
        use std::sync::atomic::AtomicUsize;

        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-idle-mount-catalogue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )));
        std::fs::create_dir(&root.0).unwrap();
        let file = root.0.join("selected.txt");
        std::fs::write(&file, b"identity").unwrap();
        let root_id = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        let topology = Arc::new(AtomicBool::new(true));
        let reads = Arc::new(AtomicUsize::new(0));
        let make = || {
            topology.store(true, Ordering::Release);
            let (topology, reads) = (topology.clone(), reads.clone());
            WatchedNameCatalogue::build(
                &root.0,
                root_id,
                WalkOptions {
                    entries: 20,
                    directories: 10,
                    depth: 3,
                    show_hidden: false,
                },
                &cancel,
                move || {
                    reads.fetch_add(1, Ordering::Relaxed);
                    topology.load(Ordering::Acquire).then(|| b"scoped".to_vec())
                },
            )
            .unwrap()
        };
        let mut background = make();
        let initial = Instant::now();
        background.maintain_at(initial).unwrap();
        let before = reads.load(Ordering::Relaxed);
        topology.store(false, Ordering::Release);
        for tick in 1..10 {
            background
                .maintain_at(initial + Duration::from_millis(tick * 200))
                .unwrap();
        }
        assert_eq!(reads.load(Ordering::Relaxed), before);
        assert_eq!(
            background.maintain_at(initial + IDLE_MOUNT_INTERVAL),
            Err(WatchedNameError::Invalidated)
        );
        assert_eq!(reads.load(Ordering::Relaxed), before + 1);

        let mut query = make();
        let mut selection = make();
        query.maintain_at(initial).unwrap();
        selection.maintain_at(initial).unwrap();
        let shown = selection
            .query_page("selected", Some(FileKind::Regular), false, None, &cancel)
            .unwrap();
        let selected = &shown.rows[0];
        topology.store(false, Ordering::Release);
        assert_eq!(
            query
                .query_page("selected", None, false, None, &cancel)
                .unwrap_err(),
            WatchedNameError::Invalidated
        );
        assert_eq!(
            selection.validate_member(
                Path::new("selected.txt"),
                selected.parent_identity,
                selected.item_identity,
                selected.activation_kind.unwrap(),
                &cancel,
            ),
            Err(WatchedNameError::Invalidated)
        );

        let mut watched = make();
        watched.maintain_at(initial).unwrap();
        let before = reads.load(Ordering::Relaxed);
        std::fs::rename(file, root.0.join("renamed.txt")).unwrap();
        assert_eq!(
            watched.maintain_at(initial + Duration::from_millis(200)),
            Err(WatchedNameError::Invalidated),
            "the ordinary watch must not wait for the mount interval"
        );
        assert_eq!(reads.load(Ordering::Relaxed), before);
    }
}
