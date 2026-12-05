//! Prototype for an index service that owns one search backend at a time.
//! Not linked into Files yet. Tokens supplement live filesystem validation;
//! they never authorize a file operation on their own.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone)]
struct Generation(Arc<GenerationTag>);
struct GenerationTag;
impl Generation {
    fn new() -> Self {
        Self(Arc::new(GenerationTag))
    }
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

enum Backend<H, F> {
    Cold,
    Hint(H),
    FullRequired,
    Full(F),
}

struct Owner<H, F> {
    backend: Backend<H, F>,
    generation: Option<Generation>,
}

impl<H, F> Owner<H, F> {
    fn cold() -> Self {
        Self {
            backend: Backend::Cold,
            generation: None,
        }
    }

    // A cancelled initial hint build leaves Cold; a declined build should
    // select FullRequired, not publish a successful empty result.
    fn install_hint(&mut self, hint: H) {
        assert!(matches!(self.backend, Backend::Cold));
        self.backend = Backend::Hint(hint);
        self.generation = Some(Generation::new());
    }

    fn require_full(&mut self, publish_unavailable: impl FnOnce()) {
        if matches!(self.backend, Backend::Cold | Backend::Hint(_)) {
            self.generation = None;
            publish_unavailable();
            // The old backend (including its watch set) is dropped here,
            // before the caller is allowed to construct the full backend.
            self.backend = Backend::FullRequired;
        }
    }

    fn ensure_full<E>(&mut self, build: impl FnOnce() -> Result<F, E>) -> Result<(), E> {
        match self.backend {
            Backend::Full(_) => return Ok(()),
            Backend::FullRequired => {}
            Backend::Cold | Backend::Hint(_) => panic!("full build requires backend handoff"),
        }
        let full = build()?;
        self.backend = Backend::Full(full);
        self.generation = Some(Generation::new());
        Ok(())
    }

    fn generation(&self) -> Option<Generation> {
        self.generation.clone()
    }
}

#[derive(Default)]
struct Panel {
    active: Option<Arc<AtomicBool>>,
}

impl Panel {
    fn begin(&mut self) -> Request {
        self.cancel();
        let live = Arc::new(AtomicBool::new(true));
        self.active = Some(live.clone());
        Request(live)
    }

    fn cancel(&mut self) {
        if let Some(previous) = self.active.take() {
            previous.store(false, Ordering::Release);
        }
    }

    fn accepts(&self, receipt: &Receipt, generation: Option<&Generation>) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &receipt.request.0))
            && receipt.is_current(generation)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
struct Request(Arc<AtomicBool>);

impl Request {
    fn live(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn bind(&self, generation: &Generation) -> Option<Receipt> {
        self.live().then(|| Receipt {
            request: self.clone(),
            generation: generation.clone(),
        })
    }
}

struct Receipt {
    request: Request,
    generation: Generation,
}

impl Receipt {
    // Check again after the blocking lookup and before publication. The
    // existing file action path additionally validates scope + live identities.
    fn is_current(&self, generation: Option<&Generation>) -> bool {
        self.request.live() && generation.is_some_and(|current| self.generation.same(current))
    }
}

// A shared prepare belongs to the currently attached panels, not to
// whichever panel first queued the walk. Keeping a warm service alone does
// not keep an unfinished walk alive.
#[derive(Default)]
struct Subscribers {
    shared: Arc<Mutex<SubscribersState>>,
}

#[derive(Default)]
struct SubscribersState {
    attached: usize,
    preparation: Option<Request>,
}

struct Subscription {
    shared: Arc<Mutex<SubscribersState>>,
    preparation: Request,
}

impl Subscribers {
    fn attach(&self) -> Subscription {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.attached == 0 {
            shared.preparation = Some(Request(Arc::new(AtomicBool::new(true))));
        }
        shared.attached = shared.attached.checked_add(1).expect("subscriber count");
        Subscription {
            shared: self.shared.clone(),
            preparation: shared
                .preparation
                .as_ref()
                .expect("active preparation")
                .clone(),
        }
    }
}

impl Subscription {
    fn preparation(&self) -> Request {
        self.preparation.clone()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.attached -= 1;
        if shared.attached == 0 {
            let preparation = shared.preparation.take().expect("active preparation");
            preparation.0.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::thread;

    struct Lease(Arc<AtomicUsize>);
    impl Lease {
        fn allocate(count: &Arc<AtomicUsize>) -> Self {
            assert_eq!(
                count.fetch_add(1, Ordering::SeqCst),
                0,
                "another backend owns watches"
            );
            Self(count.clone())
        }
    }
    impl Drop for Lease {
        fn drop(&mut self) {
            assert_eq!(self.0.fetch_sub(1, Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn handoff_withdraws_scope_and_drops_the_hint_before_full_owns_watches() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut owner = Owner::<Lease, Lease>::cold();
        owner.install_hint(Lease::allocate(&count));
        let hint_generation = owner.generation().unwrap();
        let mut panel = Panel::default();
        let old = panel.begin().bind(&hint_generation).unwrap();
        owner.require_full(|| assert_eq!(count.load(Ordering::SeqCst), 1));
        assert!(!panel.accepts(&old, owner.generation().as_ref()));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        owner
            .ensure_full(|| Ok::<_, ()>(Lease::allocate(&count)))
            .unwrap();
        let full_generation = owner.generation().unwrap();
        assert!(!hint_generation.same(&full_generation));
        assert!(!panel.accepts(&old, Some(&full_generation)));
        let current = panel.begin().bind(&full_generation).unwrap();
        assert!(panel.accepts(&current, Some(&full_generation)));
        owner
            .ensure_full(|| -> Result<Lease, ()> { panic!("duplicate full build") })
            .unwrap();
        let Backend::Full(lease) = &owner.backend else {
            panic!("full missing")
        };
        assert!(Arc::ptr_eq(&lease.0, &count));
        drop(owner);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancelled_or_failed_full_build_has_no_published_generation() {
        let mut owner = Owner::<(), ()>::cold();
        owner.require_full(|| {});
        assert_eq!(owner.ensure_full(|| Err("cancelled")), Err("cancelled"));
        assert!(owner.generation().is_none());
        assert!(matches!(owner.backend, Backend::FullRequired));
        owner.ensure_full(|| Ok::<_, ()>(())).unwrap();
        assert!(owner.generation().is_some());
    }

    #[test]
    fn two_panels_on_one_generation_do_not_displace_each_other() {
        let generation = Generation::new();
        let mut a = Panel::default();
        let mut b = Panel::default();
        let a1 = a.begin().bind(&generation).unwrap();
        let b1 = b.begin().bind(&generation).unwrap();
        assert!(a.accepts(&a1, Some(&generation)));
        assert!(b.accepts(&b1, Some(&generation)));
        assert!(!a.accepts(&b1, Some(&generation)));
        let a2 = a.begin().bind(&generation).unwrap();
        assert!(!a1.is_current(Some(&generation)));
        assert!(a.accepts(&a2, Some(&generation)));
        assert!(b.accepts(&b1, Some(&generation)));
        drop(a);
        assert!(!a2.is_current(Some(&generation)));
        assert!(b.accepts(&b1, Some(&generation)));
        drop(b);
        assert!(!b1.is_current(Some(&generation)));
    }

    #[test]
    fn prepare_lives_until_last_panel_closes_and_reopen_gets_fresh_epoch() {
        let subscribers = Subscribers::default();
        let first = subscribers.attach();
        let second = subscribers.attach();
        let old_prepare = first.preparation();
        assert!(Arc::ptr_eq(&old_prepare.0, &second.preparation().0));
        let (queued, walking) = mpsc::sync_channel(0);
        let (after_first, check_first) = mpsc::sync_channel(0);
        let (first_checked, await_first) = mpsc::sync_channel(0);
        let (after_last, check_last) = mpsc::sync_channel(0);
        let worker = thread::spawn({
            let request = old_prepare.clone();
            move || {
                queued.send(()).unwrap();
                check_first.recv().unwrap();
                assert!(
                    request.live(),
                    "a surviving subscriber still needs the walk"
                );
                first_checked.send(()).unwrap();
                check_last.recv().unwrap();
                assert!(!request.live(), "an unfinished warm walk has no subscriber");
            }
        });
        walking.recv().unwrap();
        drop(first);
        after_first.send(()).unwrap();
        await_first.recv().unwrap();
        drop(second);
        let reopened = subscribers.attach();
        assert!(reopened.preparation().live());
        assert!(!Arc::ptr_eq(&old_prepare.0, &reopened.preparation().0));
        after_last.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn close_or_replace_before_a_worker_finishes_cannot_publish_old_rows() {
        for close in [false, true] {
            let generation = Generation::new();
            let mut panel = Panel::default();
            let request = panel.begin();
            let (begun, waiting) = mpsc::sync_channel(0);
            let (release, finish) = mpsc::sync_channel(0);
            let worker = thread::spawn({
                let generation = generation.clone();
                move || {
                    let result_ticket = request.bind(&generation).unwrap();
                    begun.send(()).unwrap();
                    finish.recv().unwrap();
                    assert!(!result_ticket.is_current(Some(&generation)));
                }
            });
            waiting.recv().unwrap();
            if close {
                drop(panel);
            } else {
                let new = panel.begin().bind(&generation).unwrap();
                assert!(panel.accepts(&new, Some(&generation)));
            }
            release.send(()).unwrap();
            worker.join().unwrap();
        }
    }
}

// This uses both real backends, unlike the deterministic protocol tests.
// No GTK or default backend is changed; this proves the handoff in isolation.
#[test]
fn real_hint_handoff_keeps_sql_pagination_and_rejects_old_receipts() {
    use super::{OPTIONS, cache::RootIndex};
    use jwm_file_core::{
        Cancellation, DirectoryHandle, FileKind, HintParityError, HintParityProbe,
    };
    use jwm_file_index::{SearchKind, SearchOrder};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // The dense-query handoff and watcher-invalidated handoff are separate
    // incarnations. A healthy hint page remains complete before either.
    for watcher_change in [false, true] {
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-hint-handoff-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        )));
        fs::create_dir_all(root.0.join("nested")).unwrap();
        fs::write(root.0.join("nested/机房交接.txt"), b"selected exact file").unwrap();
        for i in 0..105 {
            fs::write(root.0.join(format!("dense-{i:03}.txt")), b"").unwrap();
        }
        let root_identity = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        let mut owner = Owner::<HintParityProbe, RootIndex>::cold();
        owner.install_hint(
            HintParityProbe::build(&root.0, root_identity, OPTIONS, &cancel).unwrap(),
        );
        let initial = owner.generation().unwrap();
        let mut a = Panel::default();
        let mut b = Panel::default();
        let mut original = None;
        for panel in [&mut a, &mut b] {
            let request = panel.begin();
            let Backend::Hint(probe) = &mut owner.backend else {
                panic!("hint backend missing");
            };
            let rows = probe
                .query("机房交接", Some(FileKind::Regular), true, &cancel)
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].0).0, "nested/机房交接.txt".as_bytes());
            assert_eq!(rows[0].1, Some(FileKind::Regular));
            let ticket = request.bind(&initial).unwrap();
            assert!(panel.accepts(&ticket, Some(&initial)));
            if original.is_none() {
                original = Some(ticket);
            }
        }
        let original = original.unwrap();
        assert!(a.accepts(&original, owner.generation().as_ref()));
        let expected = if watcher_change {
            fs::rename(
                root.0.join("nested/机房交接.txt"),
                root.0.join("nested/已改名.txt"),
            )
            .unwrap();
            HintParityError::Invalidated
        } else {
            HintParityError::Fallback
        };
        let Backend::Hint(probe) = &mut owner.backend else {
            panic!("hint backend missing");
        };
        assert_eq!(probe.query("dense-", None, false, &cancel), Err(expected));
        owner.require_full(|| {});
        assert!(!a.accepts(&original, owner.generation().as_ref()));

        owner
            .ensure_full(|| {
                let mut index = RootIndex::new(root.0.clone(), root_identity, false).unwrap();
                let summary = index.sync(false, true, &cancel).unwrap();
                assert!(!summary.incomplete && !index.limited_monitoring());
                Ok::<_, ()>(index)
            })
            .unwrap();
        assert!(!a.accepts(&original, owner.generation().as_ref()));
        let generation = owner.generation().unwrap();
        let latest = b.begin().bind(&generation).unwrap();
        let Backend::Full(index) = &mut owner.backend else {
            panic!("full backend missing");
        };
        let mut all = Vec::new();
        let mut cursor = None;
        loop {
            let page = index
                .query_filtered(
                    "dense-",
                    cursor.as_ref(),
                    SearchOrder::Path,
                    SearchKind::Regular,
                    &cancel,
                )
                .unwrap();
            all.extend(page.paths);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
            assert!(all.len() < 105, "SQL cursor did not terminate");
        }
        assert_eq!(
            all,
            (0..105)
                .map(|i| format!("dense-{i:03}.txt").into_bytes())
                .collect::<Vec<_>>()
        );
        if watcher_change {
            let page = index
                .query_filtered(
                    "机房交接",
                    None,
                    SearchOrder::Path,
                    SearchKind::Regular,
                    &cancel,
                )
                .unwrap();
            assert!(page.paths.is_empty(), "old name reappeared");
            let page = index
                .query_filtered(
                    "已改名",
                    None,
                    SearchOrder::Path,
                    SearchKind::Regular,
                    &cancel,
                )
                .unwrap();
            assert_eq!(page.paths, ["nested/已改名.txt".as_bytes()]);
            let item = page.items[0];
            jwm_file_core::validate_indexed_entry(
                &root.0,
                root_identity,
                std::path::Path::new("nested/已改名.txt"),
                item.parent_identity,
                item.identity,
                FileKind::Regular,
                &cancel,
            )
            .unwrap();
            assert_eq!(
                fs::read(root.0.join("nested/已改名.txt")).unwrap(),
                b"selected exact file"
            );
        }
        assert!(b.accepts(&latest, owner.generation().as_ref()));
    }
}
