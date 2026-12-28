use super::{Completion, Target, Trace};
use gtk4::glib;
use jwm_content_core::ByteCache;
use jwm_file_core::{
    Cancellation, FileIdentity, PreviewError, PreviewFormat, PreviewSize, PreviewVersion,
    decode_preview_image,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const FIT_BUDGET: usize = 32 * 1024 * 1024;
const MAX_FIT_ENTRIES: usize = 64;

pub(crate) fn format(name: &Path) -> Option<PreviewFormat> {
    let ext = name.extension()?;
    if ext.eq_ignore_ascii_case("png") {
        Some(PreviewFormat::Png)
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some(PreviewFormat::Jpeg)
    } else {
        None
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Location {
    parent: FileIdentity,
    name: OsString,
    file: FileIdentity,
}

impl From<&Target> for Location {
    fn from(target: &Target) -> Self {
        Self {
            parent: target.parent.identity(),
            name: target.name.clone(),
            file: target.identity,
        }
    }
}

#[derive(Clone)]
pub(super) struct Raster {
    pub(super) version: PreviewVersion,
    pub(super) source_width: u32,
    pub(super) source_height: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bytes: glib::Bytes,
}

#[derive(PartialEq, Eq)]
struct Key {
    location: Location,
    version: PreviewVersion,
    size: PreviewSize,
}

pub(super) struct Cache {
    entries: ByteCache<(Key, Raster)>,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new(FIT_BUDGET)
    }
}

impl Cache {
    fn new(budget: usize) -> Self {
        Self {
            entries: ByteCache::new(budget, MAX_FIT_ENTRIES),
        }
    }

    fn get(&mut self, key: &Key) -> Option<Raster> {
        let index = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, (old, image))| {
                old.location == key.location
                    && old.version == key.version
                    && key
                        .size
                        .dimensions(image.source_width, image.source_height)
                        .is_ok_and(|(w, h)| image.width >= w && image.height >= h)
            })
            .min_by_key(|(_, (_, image))| image.bytes.len())
            .map(|(index, _)| index)?;
        Some(self.entries.touch(index)?.1.clone())
    }

    fn insert(&mut self, key: Key, raster: Raster) {
        let weight = raster.bytes.len();
        if !self.entries.can_hold(weight) {
            return;
        }
        self.entries.retain(|(old, image)| {
            // A larger raster of the same source also satisfies every smaller
            // viewport. Release the superseded pixels before enforcing LRU so
            // resizing one image does not evict unrelated files unnecessarily.
            old.location != key.location
                || (old.version == key.version
                    && old != &key
                    && (image.width > raster.width || image.height > raster.height))
        });
        self.entries.insert((key, raster), weight);
    }
}

enum ReadState {
    Reading,
    Finished(Option<(PreviewVersion, Arc<Vec<u8>>)>),
}

// One cancellable compressed read, separate from the foreground worker. Only a
// request for this exact child may join it. Every consumer checks a fresh fd.
pub(super) struct Prefetch {
    location: Location,
    path: PathBuf,
    completion: Completion,
    cancel: Cancellation,
    state: Mutex<ReadState>,
    changed: Condvar,
}

impl Prefetch {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn release(&self) -> std::sync::mpsc::Receiver<()> {
        self.cancel();
        self.completion.wait()
    }

    pub(super) fn matches(&self, target: &Target) -> bool {
        self.location == Location::from(target) && self.cancel.check().is_ok()
    }

    pub(super) fn finished(&self) -> bool {
        matches!(*self.state.lock().unwrap(), ReadState::Finished(_))
    }

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
        let mut state = self.state.lock().unwrap();
        if matches!(*state, ReadState::Finished(_)) {
            *state = ReadState::Finished(None);
        }
        self.changed.notify_all();
    }

    pub(super) fn start(target: Target, trace: Trace) -> Option<Arc<Self>> {
        let job = Arc::new(Self {
            location: Location::from(&target),
            path: target.path.clone(),
            completion: Completion::default(),
            cancel: Cancellation::default(),
            state: Mutex::new(ReadState::Reading),
            changed: Condvar::new(),
        });
        let task = job.clone();
        thread::Builder::new()
            .name("jwm-files-preview-read-ahead".into())
            .spawn(move || {
                let result = target
                    .parent
                    .open_preview_source(&target.path, &target.name, target.identity, &task.cancel)
                    .and_then(|source| {
                        let version = source.version();
                        source
                            .read_image_bytes(&task.cancel)
                            .map(|raw| (version, Arc::new(raw)))
                    });
                trace.mark(if result.is_ok() {
                    "prefetch_read"
                } else {
                    "prefetch_dropped"
                });
                drop(target);
                task.completion.finish();
                let mut state = task.state.lock().unwrap();
                let result = result.ok().filter(|_| task.cancel.check().is_ok());
                *state = ReadState::Finished(result);
                task.changed.notify_all();
            })
            .ok()?;
        Some(job)
    }

    fn join(
        &self,
        version: PreviewVersion,
        cancel: &Cancellation,
    ) -> Result<Option<Arc<Vec<u8>>>, PreviewError> {
        let mut state = self.state.lock().unwrap();
        loop {
            cancel.check().map_err(|_| PreviewError::Cancelled)?;
            if self.cancel.check().is_err() {
                return Ok(None);
            }
            if let ReadState::Finished(ref result) = *state {
                return Ok(result
                    .as_ref()
                    .filter(|(v, _)| *v == version)
                    .map(|(_, b)| b.clone()));
            }
            // A different foreground selection must not wait for read-ahead.
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(5))
                .unwrap()
                .0;
        }
    }
}

pub(super) struct Loaded {
    raster: Raster,
    cache_key: Option<Key>,
}

impl Loaded {
    // Only the still-current generation reaches this point on the main context.
    pub(super) fn accept(self, cache: &Mutex<Cache>, trace: Trace) -> Raster {
        if let Some(key) = self.cache_key {
            let mut cache = cache.lock().unwrap();
            cache.insert(key, self.raster.clone());
            trace.fields(
                "cache_store",
                format_args!(
                    "resident_bytes={} entries={}",
                    cache.entries.bytes(),
                    cache.entries.len()
                ),
            );
        }
        self.raster
    }
}

pub(super) struct Load<'a> {
    pub(super) target: &'a Target,
    pub(super) size: PreviewSize,
    pub(super) expected: Option<PreviewVersion>,
    pub(super) cancel: &'a Cancellation,
    pub(super) cache: &'a Mutex<Cache>,
    pub(super) prefetch: Option<&'a Prefetch>,
    pub(super) trace: Trace,
}

impl Load<'_> {
    pub(super) fn run(&self, format: PreviewFormat) -> Result<Loaded, PreviewError> {
        let open_start = Instant::now();
        let source = self.target.parent.open_preview_source(
            &self.target.path,
            &self.target.name,
            self.target.identity,
            self.cancel,
        )?;
        let version = source.version();
        self.trace.fields(
            "opened",
            format_args!("open_us={}", open_start.elapsed().as_micros()),
        );
        if self.expected.is_some_and(|old| old != version) {
            return Err(PreviewError::Changed);
        }
        let key = Key {
            location: Location::from(self.target),
            version,
            size: self.size,
        };
        let fit = matches!(self.size, PreviewSize::Fit { .. });
        if fit && let Some(raster) = self.cache.lock().unwrap().get(&key) {
            source.verify(self.cancel)?;
            self.trace.mark("cache_hit");
            return Ok(Loaded {
                raster,
                cache_key: None,
            });
        }
        let disk = source.image_disk_cache();
        let cached = match disk.as_ref() {
            Some(cache) => cache.load(format, self.size, self.cancel)?,
            None => None,
        };
        let decoded = if let Some(cached) = cached {
            let current = self.target.parent.open_preview_source(
                &self.target.path,
                &self.target.name,
                self.target.identity,
                self.cancel,
            )?;
            if current.version() != version {
                return Err(PreviewError::Changed);
            }
            current.verify(self.cancel)?;
            self.trace.mark("disk_cache_hit");
            cached
        } else {
            let prefetch_start = Instant::now();
            let shared = match self.prefetch.filter(|p| p.matches(self.target)) {
                Some(job) => job.join(version, self.cancel)?,
                None => None,
            };
            let prefetch_wait_us = prefetch_start.elapsed().as_micros();
            let read_start = Instant::now();
            let bytes = if let Some(bytes) = shared {
                source.verify(self.cancel)?;
                self.trace.mark("prefetch_hit");
                bytes
            } else {
                Arc::new(source.read_image_bytes(self.cancel)?)
            };
            self.trace.fields(
                "read_end",
                format_args!(
                    "bytes={} read_us={} prefetch_wait_us={prefetch_wait_us}",
                    bytes.len(),
                    read_start.elapsed().as_micros()
                ),
            );
            match disk.as_ref() {
                Some(cache) => cache.decode(&bytes, format, self.size, self.cancel)?,
                None => decode_preview_image(&bytes, format, self.size, self.cancel)?,
            }
        };
        self.trace.fields(
            "decode_end",
            format_args!(
                "backend={} source={}x{} output={}x{} header_us={} alloc_us={} decode_us={} orient_us={} resize_us={} streamed={}",
                decoded.timings.backend,
                decoded.source_width,
                decoded.source_height,
                decoded.image.width,
                decoded.image.height,
                decoded.timings.header.as_micros(),
                decoded.timings.allocate.as_micros(),
                decoded.timings.decode.as_micros(),
                decoded.timings.orient.as_micros(),
                decoded.timings.resize.as_micros(),
                decoded.timings.streamed
            ),
        );
        let raster = Raster {
            version,
            source_width: decoded.source_width,
            source_height: decoded.source_height,
            width: decoded.image.width,
            height: decoded.image.height,
            bytes: glib::Bytes::from_owned(decoded.image.rgba),
        };
        self.cancel.check().map_err(|_| PreviewError::Cancelled)?;
        Ok(Loaded {
            raster,
            cache_key: fit.then_some(key),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::DirectoryHandle;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    };

    // A known-good 2 x 1 RGB fixture, shared in shape with the GTK smoke.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x01\x08\x02\0\0\0\x7b\x40\xe8\xdd\0\0\0\x0dIDAT\x78\x9c\x63\xf8\xcf\0\x04\xff\x01\x07\0\x01\xff\xe2\x23\x9e\x59\0\0\0\0IEND\xae\x42\x60\x82";
    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-preview-image-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn target(&self, name: &str) -> Target {
            let path = self.0.join(name);
            fs::write(&path, PNG).unwrap();
            let metadata = fs::metadata(path).unwrap();
            Target {
                parent: Arc::new(DirectoryHandle::open(&self.0).unwrap()),
                path: self.0.clone(),
                name: name.into(),
                identity: FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
                bytes: None,
                modified: None,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn version(target: &Target) -> PreviewVersion {
        target
            .parent
            .open_preview_source(
                &target.path,
                &target.name,
                target.identity,
                &Cancellation::default(),
            )
            .unwrap()
            .version()
    }

    fn fit_key(target: &Target, width: u32, height: u32) -> Key {
        Key {
            location: Location::from(target),
            version: version(target),
            size: PreviewSize::Fit { width, height },
        }
    }

    // Count the actual owned RGBA allocations, including those still shared
    // with a displayed frame. This detects retained bytes, not just a counter
    // that happens to agree with Cache::insert's bookkeeping.
    struct CountedPixels {
        rgba: Vec<u8>,
        live: Arc<AtomicUsize>,
    }

    impl AsRef<[u8]> for CountedPixels {
        fn as_ref(&self) -> &[u8] {
            &self.rgba
        }
    }

    impl Drop for CountedPixels {
        fn drop(&mut self) {
            self.live.fetch_sub(self.rgba.len(), Ordering::SeqCst);
        }
    }

    fn counted_raster(
        target: &Target,
        source: (u32, u32),
        size: (u32, u32),
        color: [u8; 4],
        live: &Arc<AtomicUsize>,
    ) -> Raster {
        let rgba = color.repeat((size.0 * size.1) as usize);
        live.fetch_add(rgba.len(), Ordering::SeqCst);
        Raster {
            version: version(target),
            source_width: source.0,
            source_height: source.1,
            width: size.0,
            height: size.1,
            bytes: glib::Bytes::from_owned(CountedPixels {
                rgba,
                live: live.clone(),
            }),
        }
    }

    #[test]
    fn growing_fit_replaces_redundant_pixels_without_evicting_another_file() {
        let fixture = Fixture::new();
        let neighbor = fixture.target("neighbor.png");
        let target = fixture.target("growing.png");
        let live = Arc::new(AtomicUsize::new(0));
        let mut cache = Cache::default();
        let neighbor_size = (1536, 1024);
        let neighbor_bytes = (neighbor_size.0 * neighbor_size.1 * 4) as usize;
        let raster = counted_raster(
            &neighbor,
            (3072, 2048),
            neighbor_size,
            [12, 34, 56, 255],
            &live,
        );
        let neighbor_pointer = raster.bytes.as_ptr();
        cache.insert(fit_key(&neighbor, neighbor_size.0, neighbor_size.1), raster);
        let mut largest_pointer = std::ptr::null_mut();
        for size in [
            (768, 576),
            (1024, 768),
            (1536, 1152),
            (2048, 1536),
            (2560, 1920),
        ] {
            let raster = counted_raster(&target, (3200, 2400), size, [71, 93, 17, 255], &live);
            largest_pointer = raster.bytes.as_ptr();
            cache.insert(fit_key(&target, size.0, size.1), raster);
            let expected = neighbor_bytes + (size.0 * size.1 * 4) as usize;
            assert_eq!(live.load(Ordering::SeqCst), expected);
            assert_eq!(cache.entries.bytes(), expected);
            assert!(cache.entries.bytes() <= FIT_BUDGET);
        }
        // Do not touch the neighbor during growth: refreshing its LRU position
        // would conceal the original redundant-raster eviction regression.
        assert_eq!(
            cache
                .get(&fit_key(&neighbor, 768, 512))
                .unwrap()
                .bytes
                .as_ptr(),
            neighbor_pointer
        );
        let small = cache.get(&fit_key(&target, 768, 576)).unwrap();
        assert_eq!(small.bytes.as_ptr(), largest_pointer);
        assert_eq!((small.width, small.height), (2560, 1920));
        assert_eq!(&small.bytes[small.bytes.len() - 4..], &[71, 93, 17, 255]);
        assert_eq!(cache.entries.len(), 2);
        drop(small);
        drop(cache);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn entry_cap_evicts_the_oldest_file_even_when_byte_budget_is_not_full() {
        let fixture = Fixture::new();
        let targets: Vec<_> = (0..=MAX_FIT_ENTRIES)
            .map(|i| fixture.target(&format!("small-{i}.png")))
            .collect();
        let cache = Mutex::new(Cache::default());
        let cancel = Cancellation::default();
        let load = |target: &Target| {
            Load {
                target,
                size: PreviewSize::Fit {
                    width: 64,
                    height: 64,
                },
                expected: None,
                cancel: &cancel,
                cache: &cache,
                prefetch: None,
                trace: Trace::new(1),
            }
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, Trace::new(1))
        };
        for target in &targets[..MAX_FIT_ENTRIES] {
            load(target);
        }
        let refreshed = load(&targets[0]);
        load(&targets[MAX_FIT_ENTRIES]);
        let mut cache = cache.lock().unwrap();
        assert_eq!(cache.entries.len(), MAX_FIT_ENTRIES);
        assert_eq!(cache.entries.bytes(), MAX_FIT_ENTRIES * 2 * 4);
        assert!(cache.entries.bytes() < FIT_BUDGET);
        assert!(cache.get(&fit_key(&targets[1], 64, 64)).is_none());
        assert_eq!(
            cache
                .get(&fit_key(&targets[0], 64, 64))
                .unwrap()
                .bytes
                .as_ptr(),
            refreshed.bytes.as_ptr()
        );
    }

    #[test]
    fn oversized_raster_is_not_retained_or_allowed_to_displace_cached_pixels() {
        let fixture = Fixture::new();
        let small = fixture.target("small.png");
        let large = fixture.target("large.png");
        let live = Arc::new(AtomicUsize::new(0));
        let mut cache = Cache::new(64);
        cache.insert(
            fit_key(&small, 2, 1),
            counted_raster(&small, (2, 1), (2, 1), [1, 2, 3, 255], &live),
        );
        cache.insert(
            fit_key(&large, 8, 4),
            counted_raster(&large, (8, 4), (8, 4), [4, 5, 6, 255], &live),
        );
        assert_eq!(live.load(Ordering::SeqCst), 8);
        assert_eq!(cache.entries.bytes(), 8);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.get(&fit_key(&large, 8, 4)).is_none());
        assert_eq!(
            &cache.get(&fit_key(&small, 2, 1)).unwrap().bytes[..4],
            &[1, 2, 3, 255]
        );
        drop(cache);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn original_bypasses_fit_cache_and_cancelled_load_cannot_use_cached_pixels() {
        let fixture = Fixture::new();
        let target = fixture.target("original.png");
        let cache = Mutex::new(Cache::default());
        let cancel = Cancellation::default();
        let fit = Load {
            target: &target,
            size: PreviewSize::Fit {
                width: 64,
                height: 64,
            },
            expected: None,
            cancel: &cancel,
            cache: &cache,
            prefetch: None,
            trace: Trace::new(1),
        };
        let original = Load {
            size: PreviewSize::Original,
            ..fit
        };
        let first = original
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, original.trace);
        assert!(cache.lock().unwrap().entries.is_empty());
        let cached = fit
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, fit.trace);
        let second = original
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, original.trace);
        assert_eq!(first.bytes, second.bytes);
        assert_ne!(cached.bytes.as_ptr(), second.bytes.as_ptr());
        assert_eq!(cache.lock().unwrap().entries.bytes(), 8);
        assert_eq!(cache.lock().unwrap().entries.len(), 1);
        cancel.cancel();
        assert!(matches!(
            fit.run(PreviewFormat::Png),
            Err(PreviewError::Cancelled)
        ));
        assert_eq!(cache.lock().unwrap().entries.bytes(), 8);
    }

    #[test]
    fn unaccepted_completion_releases_pixels_and_only_display_holds_retired_cache() {
        let fixture = Fixture::new();
        let target = fixture.target("completion.png");
        let cache = Mutex::new(Cache::default());
        let live = Arc::new(AtomicUsize::new(0));
        let loaded = || Loaded {
            raster: counted_raster(&target, (3200, 2400), (640, 480), [5, 6, 7, 255], &live),
            cache_key: Some(fit_key(&target, 640, 480)),
        };
        let generation = super::super::Generation::default();
        let old = generation.next();
        let stale = loaded();
        generation.next();
        assert!(!generation.accepts(old));
        // finish() drops an obsolete Loaded before accept(); it must never
        // populate the cache or keep an otherwise unreferenced RGBA allocation.
        drop(stale);
        assert!(cache.lock().unwrap().entries.is_empty());
        assert_eq!(live.load(Ordering::SeqCst), 0);
        let displayed = loaded().accept(&cache, Trace::new(2));
        assert_eq!(live.load(Ordering::SeqCst), 640 * 480 * 4);
        // The cache and GTK frame share pixels. Retiring the cache alone must
        // neither free displayed memory early nor keep it after the view drops.
        *cache.lock().unwrap() = Cache::default();
        assert_eq!(live.load(Ordering::SeqCst), 640 * 480 * 4);
        assert_eq!(&displayed.bytes[..4], &[5, 6, 7, 255]);
        drop(displayed);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn revisit_shares_pixels_only_after_validating_the_current_child() {
        let fixture = Fixture::new();
        let target = fixture.target("image.png");
        let cache = Mutex::new(Cache::default());
        let cancel = Cancellation::default();
        let load = Load {
            target: &target,
            size: PreviewSize::Fit {
                width: 64,
                height: 64,
            },
            expected: None,
            cancel: &cancel,
            cache: &cache,
            prefetch: None,
            trace: Trace::new(1),
        };
        let first = load
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, load.trace);
        let again = load
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, load.trace);
        assert_eq!(first.bytes.as_ptr(), again.bytes.as_ptr());
        let fit = Load {
            size: PreviewSize::Fit {
                width: 32,
                height: 32,
            },
            ..load
        };
        assert_eq!(
            first.bytes.as_ptr(),
            fit.run(PreviewFormat::Png).unwrap().raster.bytes.as_ptr()
        );
        let child = fixture.0.join(&target.name);
        fs::write(&child, vec![0; PNG.len()]).unwrap();
        // Ensure a new version even on filesystems with coarse timestamp granularity.
        std::fs::File::options()
            .write(true)
            .open(&child)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(matches!(
            Load {
                expected: Some(first.version),
                ..load
            }
            .run(PreviewFormat::Png),
            Err(PreviewError::Changed)
        ));
        assert!(matches!(
            load.run(PreviewFormat::Png),
            Err(PreviewError::NotStaticPng)
        ));
        fs::rename(&child, fixture.0.join("moved")).unwrap();
        symlink("moved", &child).unwrap();
        assert!(load.run(PreviewFormat::Png).is_err());
    }

    #[test]
    fn fit_budget_evicts_the_least_recently_used_pixels() {
        let fixture = Fixture::new();
        let cache = Mutex::new(Cache::new(16));
        let cancel = Cancellation::default();
        let load = |target: &Target| {
            Load {
                target,
                size: PreviewSize::Fit {
                    width: 64,
                    height: 64,
                },
                expected: None,
                cancel: &cancel,
                cache: &cache,
                prefetch: None,
                trace: Trace::new(1),
            }
            .run(PreviewFormat::Png)
            .unwrap()
            .accept(&cache, Trace::new(1))
        };
        let a = fixture.target("a.png");
        let b = fixture.target("b.png");
        let c = fixture.target("c.png");
        let original_a = load(&a);
        let original_b = load(&b);
        assert_eq!(load(&a).bytes.as_ptr(), original_a.bytes.as_ptr());
        load(&c);
        assert_eq!(cache.lock().unwrap().entries.bytes(), 16);
        assert_eq!(load(&a).bytes.as_ptr(), original_a.bytes.as_ptr());
        assert_ne!(load(&b).bytes.as_ptr(), original_b.bytes.as_ptr());
        assert_eq!(cache.lock().unwrap().entries.len(), 2);
    }

    #[test]
    fn changed_viewport_reuses_the_smallest_sufficient_raster() {
        let fixture = Fixture::new();
        let target = fixture.target("sized.png");
        let cancel = Cancellation::default();
        let version = target
            .parent
            .open_preview_source(&target.path, &target.name, target.identity, &cancel)
            .unwrap()
            .version();
        let key = |width, height| Key {
            location: Location::from(&target),
            version,
            size: PreviewSize::Fit { width, height },
        };
        let mut cache = Cache::default();
        // A later smaller insertion must not evict a larger raster needed by
        // a future viewport. When both remain, prefer the sufficient minimum.
        for (w, h) in [(8, 4), (4, 2)] {
            cache.insert(
                key(w, h),
                Raster {
                    version,
                    source_width: 16,
                    source_height: 8,
                    width: w,
                    height: h,
                    bytes: glib::Bytes::from_owned(vec![0; (w * h * 4) as usize]),
                },
            );
        }
        assert_eq!(cache.get(&key(3, 100)).unwrap().width, 4);
        assert_eq!(cache.get(&key(100, 3)).unwrap().width, 8);
        assert!(cache.get(&key(15, 7)).is_none());
    }

    #[test]
    fn compressed_read_ahead_checks_version_and_releases_cancelled_bytes() {
        let fixture = Fixture::new();
        let target = fixture.target("next.png");
        let cancel = Cancellation::default();
        let version = || {
            target
                .parent
                .open_preview_source(&target.path, &target.name, target.identity, &cancel)
                .unwrap()
                .version()
        };
        let first = version();
        let job = Prefetch::start(target.clone(), Trace::new(1)).unwrap();
        let loaded = job.join(first, &cancel).unwrap().unwrap();
        assert_eq!(loaded.as_slice(), PNG);
        fs::write(fixture.0.join(&target.name), b"changed").unwrap();
        assert!(job.join(version(), &cancel).unwrap().is_none());
        job.cancel();
        assert_eq!(Arc::strong_count(&loaded), 1);
        assert!(!job.matches(&target));
        assert!(job.join(first, &cancel).unwrap().is_none());
    }

    #[test]
    fn read_ahead_release_waits_until_the_pinned_parent_has_been_dropped() {
        let fixture = Fixture::new();
        let target = fixture.target("pending.png");
        let parent = Arc::downgrade(&target.parent);
        let job = Prefetch::start(target, Trace::new(1)).unwrap();
        job.release().recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(parent.upgrade().is_none());
    }
}
