//! Bounded CPU thumbnail decoding. The owner presents accepted replies on GTK.
use jwm_content_core::ByteCache;
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, PreviewError, PreviewFormat, PreviewSize,
    PreviewVersion, decode_preview_image,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    io,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

pub(crate) const VISIBLE_LIMIT: usize = 128;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 256;
// Keep more normal and small thumbnails without spending the extra slots on
// larger requests. The existing byte limit still applies to every raster.
const SMALL_CACHE_EDGE: u32 = 56;
const SMALL_CACHE_ENTRIES: usize = 512;

/// Opt-in process aggregates; cache and mailbox peaks are per loader, not sums.
/// Decoder successes can still fail final route/version checks or be discarded
/// as stale. Cache hits/misses refer to the in-memory raster cache. Disk cache
/// hits avoid decoder metrics. Hits count only verified rasters returned by `load`.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DiagnosticsSnapshot {
    pub(crate) cache_hits: u64,
    pub(crate) cache_misses: u64,
    pub(crate) decode_starts: u64,
    pub(crate) decode_successes: u64,
    pub(crate) decode_wall_ns_total: u64,
    pub(crate) decode_wall_ns_max: u64,
    pub(crate) cancel_signals: u64,
    pub(crate) cancelled_results: u64,
    /// Includes cancelled/stopping results refused by the publication fence.
    pub(crate) stale_drops: u64,
    pub(crate) pending_drops: u64,
    pub(crate) ready_drops: u64,
    pub(crate) load_errors: u64,
    pub(crate) replies_ready: u64,
    pub(crate) replies_taken: u64,
    pub(crate) active_loads_current: u64,
    pub(crate) active_loads_peak: u64,
    pub(crate) max_pending_per_loader: u64,
    pub(crate) max_requested_per_loader: u64,
    pub(crate) max_ready_per_loader: u64,
    pub(crate) max_cache_entries_per_loader: u64,
    pub(crate) max_cache_bytes_per_loader: u64,
    pub(crate) visible_limit: u64,
    pub(crate) cache_entry_limit: u64,
    /// Raster bytes only; excludes keys, GTK textures and allocator overhead.
    pub(crate) cache_byte_limit: u64,
}

#[derive(Default)]
struct Diagnostics {
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    decode_starts: AtomicU64,
    decode_successes: AtomicU64,
    decode_wall_ns_total: AtomicU64,
    decode_wall_ns_max: AtomicU64,
    cancel_signals: AtomicU64,
    cancelled_results: AtomicU64,
    stale_drops: AtomicU64,
    pending_drops: AtomicU64,
    ready_drops: AtomicU64,
    load_errors: AtomicU64,
    replies_ready: AtomicU64,
    replies_taken: AtomicU64,
    active_loads_current: AtomicU64,
    active_loads_peak: AtomicU64,
    max_pending_per_loader: AtomicU64,
    max_requested_per_loader: AtomicU64,
    max_ready_per_loader: AtomicU64,
    max_cache_entries_per_loader: AtomicU64,
    max_cache_bytes_per_loader: AtomicU64,
}
fn diagnostics() -> Option<Arc<Diagnostics>> {
    static METRICS: OnceLock<Option<Arc<Diagnostics>>> = OnceLock::new();
    METRICS
        .get_or_init(|| {
            (std::env::var_os("JWM_FILE_THUMBNAIL_METRICS").as_deref()
                == Some(std::ffi::OsStr::new("1")))
            .then(|| Arc::new(Diagnostics::default()))
        })
        .clone()
}
#[cfg(test)]
pub(crate) fn diagnostics_snapshot() -> Option<DiagnosticsSnapshot> {
    let metrics = diagnostics()?;
    macro_rules! value {
        ($field:ident) => {
            metrics.$field.load(Ordering::Relaxed)
        };
    }
    Some(DiagnosticsSnapshot {
        cache_hits: value!(cache_hits),
        cache_misses: value!(cache_misses),
        decode_starts: value!(decode_starts),
        decode_successes: value!(decode_successes),
        decode_wall_ns_total: value!(decode_wall_ns_total),
        decode_wall_ns_max: value!(decode_wall_ns_max),
        cancel_signals: value!(cancel_signals),
        cancelled_results: value!(cancelled_results),
        stale_drops: value!(stale_drops),
        pending_drops: value!(pending_drops),
        ready_drops: value!(ready_drops),
        load_errors: value!(load_errors),
        replies_ready: value!(replies_ready),
        replies_taken: value!(replies_taken),
        active_loads_current: value!(active_loads_current),
        active_loads_peak: value!(active_loads_peak),
        max_pending_per_loader: value!(max_pending_per_loader),
        max_requested_per_loader: value!(max_requested_per_loader),
        max_ready_per_loader: value!(max_ready_per_loader),
        max_cache_entries_per_loader: value!(max_cache_entries_per_loader),
        max_cache_bytes_per_loader: value!(max_cache_bytes_per_loader),
        visible_limit: VISIBLE_LIMIT as u64,
        cache_entry_limit: SMALL_CACHE_ENTRIES as u64,
        cache_byte_limit: CACHE_BYTES as u64,
    })
}
impl Diagnostics {
    fn mailbox(&self, state: &State) {
        self.max_pending_per_loader
            .fetch_max(state.pending.len() as u64, Ordering::Relaxed);
        self.max_requested_per_loader
            .fetch_max(state.requested.len() as u64, Ordering::Relaxed);
        self.max_ready_per_loader
            .fetch_max(state.ready.len() as u64, Ordering::Relaxed);
    }
    fn cancel(&self, cancel: &Cancellation) {
        if cancel.check().is_ok() {
            self.cancel_signals.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Request {
    pub(crate) token: u64,
    pub(crate) parent: Arc<DirectoryHandle>,
    pub(crate) path: PathBuf,
    pub(crate) name: OsString,
    pub(crate) identity: FileIdentity,
    pub(crate) format: PreviewFormat,
    pub(crate) size: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Target {
    parent: FileIdentity,
    path: PathBuf,
    name: OsString,
    identity: FileIdentity,
    format: PreviewFormat,
    size: u32,
}

impl Request {
    fn target(&self) -> Target {
        Target {
            parent: self.parent.identity(),
            path: self.path.clone(),
            name: self.name.clone(),
            identity: self.identity,
            format: self.format,
            size: self.size.clamp(32, 256),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Raster {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Arc<[u8]>,
}

pub(crate) struct Reply {
    pub(crate) token: u64,
    pub(crate) result: Result<Raster, PreviewError>,
}

struct Active {
    token: u64,
    target: Target,
    cancel: Cancellation,
}

#[derive(Default)]
struct State {
    requested: HashMap<u64, Target>,
    pending: VecDeque<Request>,
    ready: VecDeque<Reply>,
    active: Option<Active>,
    releases: Vec<mpsc::Sender<()>>,
    stopping: bool,
}

pub(crate) struct Loader {
    shared: Arc<(Mutex<State>, Condvar)>,
    diagnostics: Option<Arc<Diagnostics>>,
}

impl Loader {
    pub(crate) fn start(notify: impl Fn() + Send + 'static) -> io::Result<Self> {
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let worker = shared.clone();
        let diagnostics = diagnostics();
        let worker_metrics = diagnostics.clone();
        thread::Builder::new()
            .name("jwm-files-thumbnails".into())
            .spawn(move || run(worker, notify, worker_metrics))?;
        Ok(Self {
            shared,
            diagnostics,
        })
    }

    /// Replace the wanted viewport. Tokens identify one exact row binding.
    /// Retained tokens are not decoded again until they leave and re-enter.
    pub(crate) fn replace_visible(&self, requests: Vec<Request>) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().expect("thumbnail mailbox poisoned");
        if state.stopping {
            return;
        }
        let waiting = std::mem::take(&mut state.pending);
        let old_pending = waiting.len();
        let waiting_tokens: HashSet<_> = waiting.iter().map(|request| request.token).collect();
        let mut kept_waiting = 0usize;
        let mut wanted = HashMap::new();
        let mut pending = VecDeque::new();
        for request in requests.into_iter().take(VISIBLE_LIMIT) {
            let target = request.target();
            if wanted.contains_key(&request.token) {
                continue;
            }
            let token = request.token;
            let retained = state.requested.get(&token) == Some(&target);
            let active = state.active.as_ref().is_some_and(|active| {
                active.token == request.token
                    && active.target == target
                    && active.cancel.check().is_ok()
            });
            if (waiting_tokens.contains(&request.token) || !retained) && !active {
                if retained && waiting_tokens.contains(&request.token) {
                    kept_waiting += 1;
                }
                pending.push_back(request);
            }
            wanted.insert(token, target);
        }
        state.pending = pending;
        drop(waiting);
        if let Some(metrics) = &self.diagnostics {
            metrics.pending_drops.fetch_add(
                old_pending.saturating_sub(kept_waiting) as u64,
                Ordering::Relaxed,
            );
        }
        if let Some(active) = &state.active
            && wanted.get(&active.token) != Some(&active.target)
        {
            if let Some(metrics) = &self.diagnostics {
                metrics.cancel(&active.cancel);
            }
            active.cancel.cancel();
        }
        // A retained token whose target changed must not consume the old result.
        let previous = std::mem::take(&mut state.requested);
        let old_ready = state.ready.len();
        state.ready.retain(|reply| {
            wanted
                .get(&reply.token)
                .is_some_and(|target| previous.get(&reply.token) == Some(target))
        });
        state.requested = wanted;
        if let Some(metrics) = &self.diagnostics {
            metrics
                .ready_drops
                .fetch_add((old_ready - state.ready.len()) as u64, Ordering::Relaxed);
            metrics.mailbox(&state);
        }
        drop(state);
        wake.notify_one();
    }

    pub(crate) fn take_ready(&self) -> Vec<Reply> {
        let mut state = self.shared.0.lock().expect("thumbnail mailbox poisoned");
        if let Some(metrics) = &self.diagnostics {
            metrics
                .replies_taken
                .fetch_add(state.ready.len() as u64, Ordering::Relaxed);
        }
        state.ready.drain(..).collect()
    }

    pub(crate) fn clear(&self) {
        self.replace_visible(Vec::new());
    }

    pub(crate) fn release_directory(&self) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::channel();
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().expect("thumbnail mailbox poisoned");
        if let Some(metrics) = &self.diagnostics {
            metrics
                .pending_drops
                .fetch_add(state.pending.len() as u64, Ordering::Relaxed);
            metrics
                .ready_drops
                .fetch_add(state.ready.len() as u64, Ordering::Relaxed);
        }
        state.pending.clear();
        state.requested.clear();
        state.ready.clear();
        if let Some(active) = &state.active {
            if let Some(metrics) = &self.diagnostics {
                metrics.cancel(&active.cancel);
            }
            active.cancel.cancel();
        }
        state.releases.push(send);
        drop(state);
        wake.notify_one();
        receive
    }

    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        let state = self.shared.0.lock().expect("thumbnail mailbox poisoned");
        state
            .pending
            .iter()
            .map(|request| request.path.clone())
            .chain(state.active.iter().map(|active| active.target.path.clone()))
            .collect()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().expect("thumbnail mailbox poisoned");
        state.stopping = true;
        if let Some(metrics) = &self.diagnostics {
            metrics
                .pending_drops
                .fetch_add(state.pending.len() as u64, Ordering::Relaxed);
            metrics
                .ready_drops
                .fetch_add(state.ready.len() as u64, Ordering::Relaxed);
        }
        state.pending.clear();
        state.requested.clear();
        state.ready.clear();
        if let Some(active) = &state.active {
            if let Some(metrics) = &self.diagnostics {
                metrics.cancel(&active.cancel);
            }
            active.cancel.cancel();
        }
        drop(state);
        // OS reads may remain blocked on detached devices. Never join on GTK.
        wake.notify_one();
    }
}

struct Cached {
    target: Target,
    version: PreviewVersion,
    raster: Raster,
}

struct Cache {
    entries: ByteCache<Cached>,
    diagnostics: Option<Arc<Diagnostics>>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            entries: ByteCache::new(CACHE_BYTES, SMALL_CACHE_ENTRIES),
            diagnostics: None,
        }
    }
}

impl Cache {
    fn get(&mut self, target: &Target, version: PreviewVersion) -> Option<Raster> {
        let index = self
            .entries
            .iter()
            .position(|entry| &entry.target == target && entry.version == version)?;
        Some(self.entries.touch(index)?.raster.clone())
    }

    fn insert(&mut self, target: Target, version: PreviewVersion, raster: Raster) {
        let weight = raster.rgba.len();
        if !self.entries.can_hold(weight) {
            return;
        }
        self.entries.retain(|entry| {
            !(entry.target.parent == target.parent
                && entry.target.path == target.path
                && entry.target.name == target.name)
        });
        if target.size > SMALL_CACHE_EDGE {
            while self.entries.len() >= CACHE_ENTRIES {
                self.entries.remove(0);
            }
        }
        self.entries.insert(
            Cached {
                target,
                version,
                raster,
            },
            weight,
        );
        if let Some(metrics) = &self.diagnostics {
            metrics
                .max_cache_entries_per_loader
                .fetch_max(self.entries.len() as u64, Ordering::Relaxed);
            metrics
                .max_cache_bytes_per_loader
                .fetch_max(self.entries.bytes() as u64, Ordering::Relaxed);
        }
    }
}

fn load(
    request: &Request,
    cancel: &Cancellation,
    cache: &mut Cache,
) -> Result<Raster, PreviewError> {
    let target = request.target();
    let source = request.parent.open_preview_source(
        &request.path,
        &request.name,
        request.identity,
        cancel,
    )?;
    let version = source.version();
    let metrics = cache.diagnostics.clone();
    let cached = cache.get(&target, version);
    let cache_hit = cached.is_some();
    let raster = if let Some(raster) = cached {
        source.verify(cancel)?;
        raster
    } else {
        if let Some(metrics) = &metrics {
            metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
        }
        let size = PreviewSize::Fit {
            width: target.size,
            height: target.size,
        };
        let disk = source.image_disk_cache();
        let cached = match disk.as_ref() {
            Some(cache) => cache.load(request.format, size, cancel)?,
            None => None,
        };
        let decoded = if let Some(cached) = cached {
            cached
        } else {
            let bytes = source.read_image_bytes(cancel)?;
            let started = metrics.as_ref().map(|_| Instant::now());
            if let Some(metrics) = &metrics {
                metrics.decode_starts.fetch_add(1, Ordering::Relaxed);
            }
            let decoded = match disk.as_ref() {
                Some(cache) => cache.decode(&bytes, request.format, size, cancel),
                None => decode_preview_image(&bytes, request.format, size, cancel),
            };
            if let Some((metrics, started)) = metrics.as_ref().zip(started) {
                let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                metrics
                    .decode_wall_ns_total
                    .fetch_add(elapsed, Ordering::Relaxed);
                metrics
                    .decode_wall_ns_max
                    .fetch_max(elapsed, Ordering::Relaxed);
            }
            let decoded = decoded?;
            if let Some(metrics) = &metrics {
                metrics.decode_successes.fetch_add(1, Ordering::Relaxed);
            }
            decoded
        };
        Raster {
            width: decoded.image.width,
            height: decoded.image.height,
            rgba: decoded.image.rgba.into(),
        }
    };
    // Decode and cache lookup can overlap a leaf replacement. Reopen the exact
    // displayed child before returning any pixels, including cached rasters.
    let current = request.parent.open_preview_source(
        &request.path,
        &request.name,
        request.identity,
        cancel,
    )?;
    if current.version() != version {
        return Err(PreviewError::Changed);
    }
    current.verify(cancel)?;
    cache.insert(target, version, raster.clone());
    if cache_hit && let Some(metrics) = &metrics {
        metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
    }
    Ok(raster)
}

fn run(
    shared: Arc<(Mutex<State>, Condvar)>,
    notify: impl Fn(),
    diagnostics: Option<Arc<Diagnostics>>,
) {
    let (lock, wake) = &*shared;
    let mut cache = Cache {
        diagnostics: diagnostics.clone(),
        ..Cache::default()
    };
    loop {
        let (request, cancel) = {
            let state = lock.lock().expect("thumbnail mailbox poisoned");
            let mut state = wake
                .wait_while(state, |s| {
                    !s.stopping && s.pending.is_empty() && s.releases.is_empty()
                })
                .expect("thumbnail mailbox poisoned");
            if state.stopping || !state.releases.is_empty() {
                let releases = std::mem::take(&mut state.releases);
                let stopping = state.stopping;
                drop(state);
                cache = Cache {
                    diagnostics: diagnostics.clone(),
                    ..Cache::default()
                };
                for release in releases {
                    let _ = release.send(());
                }
                if !stopping {
                    continue;
                }
                return;
            }
            let request = state.pending.pop_front().expect("pending thumbnail");
            let cancel = Cancellation::default();
            state.active = Some(Active {
                token: request.token,
                target: request.target(),
                cancel: cancel.clone(),
            });
            (request, cancel)
        };
        if let Some(metrics) = &diagnostics {
            let active = metrics.active_loads_current.fetch_add(1, Ordering::Relaxed) + 1;
            metrics
                .active_loads_peak
                .fetch_max(active, Ordering::Relaxed);
        }
        let result = load(&request, &cancel, &mut cache);
        if let Some(metrics) = &diagnostics {
            metrics.active_loads_current.fetch_sub(1, Ordering::Relaxed);
            if result.is_err() {
                metrics.load_errors.fetch_add(1, Ordering::Relaxed);
            }
            if cancel.check().is_err() {
                metrics.cancelled_results.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut state = lock.lock().expect("thumbnail mailbox poisoned");
        state.active = None;
        if !state.stopping
            && cancel.check().is_ok()
            && state.requested.get(&request.token) == Some(&request.target())
        {
            state.ready.push_back(Reply {
                token: request.token,
                result,
            });
            if let Some(metrics) = &diagnostics {
                metrics.replies_ready.fetch_add(1, Ordering::Relaxed);
                metrics.mailbox(&state);
            }
            drop(state);
            notify();
        } else if let Some(metrics) = &diagnostics {
            metrics.stale_drops.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{
            ffi::OsStringExt,
            fs::{MetadataExt, symlink},
        },
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x01\x08\x02\0\0\0\x7b\x40\xe8\xdd\0\0\0\x0dIDAT\x78\x9c\x63\xf8\xcf\0\x04\xff\x01\x07\0\x01\xff\xe2\x23\x9e\x59\0\0\0\0IEND\xae\x42\x60\x82";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-thumbnail-loader-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn request(&self, token: u64) -> Request {
            let name = OsString::from_vec(b"raw image %\x80.png".to_vec());
            let path = self.0.join(&name);
            if !path.exists() {
                fs::write(&path, PNG).unwrap();
            }
            let meta = fs::metadata(path).unwrap();
            Request {
                token,
                parent: Arc::new(DirectoryHandle::open(&self.0).unwrap()),
                path: self.0.clone(),
                name,
                identity: FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                },
                format: PreviewFormat::Png,
                size: 128,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn reply(loader: &Loader) -> Reply {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut replies = loader.take_ready();
            if !replies.is_empty() {
                assert_eq!(replies.len(), 1);
                return replies.remove(0);
            }
            assert!(Instant::now() < deadline, "thumbnail worker did not reply");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn cached_pixels_require_the_current_version_and_exact_native_leaf() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let mut cache = Cache::default();
        let first = load(&request, &Cancellation::default(), &mut cache).unwrap();
        assert_eq!((first.width, first.height), (2, 1));
        let cached = load(&request, &Cancellation::default(), &mut cache).unwrap();
        assert!(Arc::ptr_eq(&first.rgba, &cached.rgba));
        fs::write(fixture.0.join(&request.name), b"changed contents").unwrap();
        assert!(load(&request, &Cancellation::default(), &mut cache).is_err());
        fs::remove_file(fixture.0.join(&request.name)).unwrap();
        symlink("missing", fixture.0.join(&request.name)).unwrap();
        assert!(matches!(
            load(&request, &Cancellation::default(), &mut cache),
            Err(PreviewError::NotRegular)
        ));
    }

    #[test]
    fn retained_demands_complete_once_and_retired_replies_are_discarded() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let loader = Loader::start(|| {}).unwrap();
        loader.replace_visible(vec![request.clone()]);
        let ready = reply(&loader);
        assert_eq!(ready.token, 1);
        assert_eq!(ready.result.unwrap().rgba.len(), 8);
        loader.replace_visible(vec![request.clone()]);
        {
            let state = loader.shared.0.lock().unwrap();
            assert!(state.pending.is_empty());
            assert!(state.active.is_none());
            assert!(state.ready.is_empty());
        }
        loader.clear();
        loader.replace_visible(vec![request]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while loader.shared.0.lock().unwrap().ready.is_empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        loader.clear();
        assert!(loader.take_ready().is_empty());
    }

    #[test]
    fn release_acknowledges_after_pending_parent_handles_are_gone() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let parent = Arc::downgrade(&request.parent);
        let loader = Loader::start(|| {}).unwrap();
        loader.replace_visible(
            (1..=VISIBLE_LIMIT)
                .map(|token| Request {
                    token: token as u64,
                    ..request.clone()
                })
                .collect(),
        );
        drop(request);
        let released = loader.release_directory();
        released.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(parent.upgrade().is_none());
        assert!(loader.paths().is_empty());
        assert!(loader.take_ready().is_empty());
    }

    #[test]
    fn viewport_churn_bounds_work_and_cancels_removed_active_requests() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let loader = Loader {
            shared,
            diagnostics: None,
        };
        let cancel = Cancellation::default();
        loader.shared.0.lock().unwrap().active = Some(Active {
            token: request.token,
            target: request.target(),
            cancel: cancel.clone(),
        });
        loader.replace_visible(
            (2..1000)
                .map(|token| Request {
                    token,
                    ..request.clone()
                })
                .collect(),
        );
        let state = loader.shared.0.lock().unwrap();
        assert!(cancel.check().is_err());
        assert_eq!(state.pending.len(), VISIBLE_LIMIT);
        assert_eq!(state.requested.len(), VISIBLE_LIMIT);
    }

    #[test]
    fn viewport_order_prioritizes_new_top_rows_without_requeueing_finished_work() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let make = |token| Request {
            token,
            ..request.clone()
        };
        let state = State {
            requested: (1..=4).map(|token| (token, make(token).target())).collect(),
            pending: [make(3), make(2)].into(),
            active: Some(Active {
                token: 1,
                target: make(1).target(),
                cancel: Cancellation::default(),
            }),
            ready: [Reply {
                token: 4,
                result: Err(PreviewError::Changed),
            }]
            .into(),
            ..State::default()
        };
        let loader = Loader {
            shared: Arc::new((Mutex::new(state), Condvar::new())),
            diagnostics: None,
        };
        loader.replace_visible(vec![make(5), make(2), make(1), make(4), make(3)]);
        let state = loader.shared.0.lock().unwrap();
        assert_eq!(
            state
                .pending
                .iter()
                .map(|request| request.token)
                .collect::<Vec<_>>(),
            [5, 2, 3]
        );
        assert_eq!(state.ready.len(), 1);
        assert!(state.active.as_ref().unwrap().cancel.check().is_ok());
    }

    #[test]
    fn cancelled_same_token_target_is_queued_again_after_viewport_aba() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let cancel = Cancellation::default();
        let state = State {
            requested: [(1, request.target())].into(),
            active: Some(Active {
                token: 1,
                target: request.target(),
                cancel: cancel.clone(),
            }),
            ..State::default()
        };
        let loader = Loader {
            shared: Arc::new((Mutex::new(state), Condvar::new())),
            diagnostics: None,
        };
        loader.clear();
        assert!(cancel.check().is_err());
        loader.replace_visible(vec![request]);
        assert_eq!(
            loader
                .shared
                .0
                .lock()
                .unwrap()
                .pending
                .front()
                .unwrap()
                .token,
            1
        );
    }

    #[test]
    fn raster_cache_evicts_old_pixels_by_memory_and_entry_limits() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let source = request
            .parent
            .open_preview_source(
                &request.path,
                &request.name,
                request.identity,
                &Cancellation::default(),
            )
            .unwrap();
        let mut cache = Cache::default();
        for index in 0..300 {
            let mut target = request.target();
            target.size = 256;
            target.name = format!("image-{index}.png").into();
            cache.insert(
                target,
                source.version(),
                Raster {
                    width: 256,
                    height: 256,
                    rgba: vec![0; 256 * 256 * 4].into(),
                },
            );
        }
        assert!(cache.entries.bytes() <= CACHE_BYTES);
        assert!(cache.entries.len() <= CACHE_ENTRIES);
        assert_eq!(
            cache.entries.bytes(),
            cache
                .entries
                .iter()
                .map(|entry| entry.raster.rgba.len())
                .sum::<usize>()
        );
        assert!(cache.get(&request.target(), source.version()).is_none());
    }

    #[test]
    fn small_rasters_keep_recent_tiles_within_the_entry_limit() {
        let fixture = Fixture::new();
        let request = fixture.request(1);
        let source = request
            .parent
            .open_preview_source(
                &request.path,
                &request.name,
                request.identity,
                &Cancellation::default(),
            )
            .unwrap();
        let target = |index| {
            let mut item = request.target();
            item.name = format!("tile-{index}.png").into();
            item.size = SMALL_CACHE_EDGE;
            item
        };
        let raster = Raster {
            width: 56,
            height: 42,
            rgba: vec![0; 56 * 42 * 4].into(),
        };
        let mut cache = Cache::default();
        for index in 0..SMALL_CACHE_ENTRIES {
            cache.insert(target(index), source.version(), raster.clone());
        }
        assert_eq!(cache.entries.bytes(), SMALL_CACHE_ENTRIES * 56 * 42 * 4);
        assert!(cache.get(&target(0), source.version()).is_some());
        cache.insert(target(SMALL_CACHE_ENTRIES), source.version(), raster);
        assert_eq!(cache.entries.len(), SMALL_CACHE_ENTRIES);
        assert!(cache.get(&target(1), source.version()).is_none());
        assert!(cache.get(&target(0), source.version()).is_some());

        let mut large = target(SMALL_CACHE_ENTRIES + 1);
        large.size = 120;
        cache.insert(
            large.clone(),
            source.version(),
            Raster {
                width: 120,
                height: 90,
                rgba: vec![0; 120 * 90 * 4].into(),
            },
        );
        assert_eq!(cache.entries.len(), CACHE_ENTRIES);
        assert_eq!(
            cache.entries.bytes(),
            (CACHE_ENTRIES - 1) * 56 * 42 * 4 + 120 * 90 * 4
        );
        assert!(cache.get(&large, source.version()).is_some());
        assert!(cache.get(&target(0), source.version()).is_some());
    }
}
