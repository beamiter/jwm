//! Per-row application icons for the launcher and the window switcher.
//!
//! The system-UI payload (`SystemUiOverlay`) is strings-only and its
//! construction site is shared with features that must not see this channel,
//! so row icons travel in a side band instead: the window manager publishes
//! the raster paths it resolved for the rows it is about to push, and the
//! compositor picks the band up when — and only when — the overlay it
//! receives carries exactly those rows. Everything here is the shared half of
//! that exchange: the band itself, the decode workers, and the texture-cache
//! policy. Uploading pixels and deleting names stay with each renderer, the
//! same split `wallpaper.rs` uses for the picker's side preview.
//!
//! Three rules the pieces encode:
//!
//! *The event thread and the frame never touch a file.* The WM resolves icon
//! names to raster paths at row-build time through `xbar_core`'s cached
//! resolver; the decode below runs on a gated worker and reports over a
//! channel, exactly like the wallpaper loaders.
//!
//! *A miss is an answer.* A path that will not decode is remembered for the
//! life of the panel, so a broken theme cannot turn a 500-row scroll into a
//! retry storm of failed decodes.
//!
//! *Text-only panels are untouched.* The band is `None` for them, the
//! geometry module reserves no icon column, and the pixels are identical to a
//! build without this feature.
//!
//! *In-memory PNGs stay off disk.* Clipboard history never writes files; its
//! picker registers PNG bytes under a `jwm-mem:` key the decode worker reads
//! back. The store is GC'd against the published band so a closed panel
//! cannot keep thumbnail copies forever.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use crate::sync_ext::MutexExt as _;

/// A single upload serves both the 24px row and the larger detail pane.
/// The bounded cache holds at most 16 MiB even if every slot is a PNG.
pub(crate) const ROW_ICON_DECODE_EDGE: u32 = 48;
const CLIPBOARD_DECODE_EDGE: u32 = 256;

/// Prefix of every in-memory PNG key the clipboard picker registers. The
/// decode worker treats these as byte bags, never as filesystem paths.
pub(crate) const MEMORY_ICON_PREFIX: &str = "jwm-mem:";

/// The FontAwesome-4 `file-image-o` glyph clipboard PNG rows lead with —
/// stripped from the rasterized text once the real thumbnail texture has
/// uploaded, the same way [`WINDOW_ROW_GLYPH`] is stripped for windows.
pub(crate) const CLIPBOARD_PNG_GLYPH: &str = "\u{f1c5} ";

/// Textures held at once. The visible window is at most 14 rows today; the
/// headroom lets a list scrolled back and forth keep its icons without
/// re-decoding, while a long one-way scroll cannot grow the cache without
/// limit.
const MAX_TEXTURES: usize = 64;

/// Bound receivers and their decoded pixels independently of the visible
/// band's waiting paths. A completed worker can still occupy a receiver.
const MAX_PENDING: usize = 32;

/// Misses remembered per panel. The launcher list can be long; this keeps the
/// no-retry promise without letting a theme full of holes grow the set
/// forever. A path past the cap may be retried once when it is scrolled back
/// into view — rare, and bounded by the visible rows per sync.
const MAX_MISSES: usize = 256;

/// Rows the band ever carries. The windowed lists send at most 28 today; the
/// bound keeps a pathological caller from turning the band into an
/// unbounded allocation.
const MAX_BAND_ROWS: usize = 64;

/// Decoded pixels of one row icon, ready for a renderer-specific upload.
pub(crate) struct RowIconData {
    pub(crate) rgba: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

fn decode_gate() -> &'static Mutex<usize> {
    static GATE: OnceLock<Mutex<usize>> = OnceLock::new();
    GATE.get_or_init(|| {
        let max = std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(2);
        Mutex::new(max)
    })
}

/// Admission happens before creating a thread. Closing and reopening a panel
/// therefore cannot accumulate sleeping workers behind the decode limit.
struct DecodePermit(&'static Mutex<usize>);

impl DecodePermit {
    fn try_acquire(gate: &'static Mutex<usize>) -> Option<Self> {
        let mut available = gate.lock_safe();
        if *available == 0 {
            return None;
        }
        *available -= 1;
        Some(Self(gate))
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        *self.0.lock_safe() += 1;
    }
}

type DecodeRequest<T> = std::io::Result<Option<mpsc::Receiver<T>>>;

fn spawn_decode<T: Send + 'static>(
    gate: &'static Mutex<usize>,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> DecodeRequest<T> {
    let Some(permit) = DecodePermit::try_acquire(gate) else {
        return Ok(None);
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("jwm-row-icon".into())
        .spawn(move || {
            let _permit = permit;
            if let Some(data) = work() {
                let _ = tx.send(data);
            }
        })?;
    Ok(Some(rx))
}

/// Include track identity so a player reusing a cover filename cannot
/// show a late result from a different song.
pub(crate) fn cover_key(path: &str, player: &str, title: &str, artist: &str) -> String {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (player, title, artist).hash(&mut hash);
    format!("jwm-cover:{:016x}:{path}", hash.finish())
}

/// Decode one icon on a background thread. Same worker pattern as the
/// wallpaper picker's side preview — decode gate, bounded thumbnail, channel
/// back. Busy workers return Ok(None) for the next poll. Failure to start a
/// worker returns Err. An unreadable file closes its receiver without sending,
/// so the cache records a miss. `jwm-mem:` keys load
/// registered PNG bytes instead of touching the filesystem.
fn decode_async(path: &str) -> DecodeRequest<RowIconData> {
    let path = path.to_string();
    spawn_decode(decode_gate(), move || {
        let memory = path.starts_with(MEMORY_ICON_PREFIX);
        let cover = path
            .strip_prefix("jwm-cover:")
            .and_then(|key| key.split_once(':'))
            .map(|(_, path)| path);
        let img = if let Some(path) = cover {
            crate::backend::compositor_common::image_source::open_regular_image_bounded(
                path,
                4096,
                4096,
                8 * 1024 * 1024,
            )
            .ok()?
        } else if memory {
            let bytes = memory_icon_bytes(&path)?;
            match image::load_from_memory(&bytes) {
                Ok(img) => img,
                Err(e) => {
                    log::debug!("compositor: no row icon for memory key '{path}': {e}");
                    return None;
                }
            }
        } else {
            match crate::backend::compositor_common::image_source::open_regular_image(&path) {
                Ok(img) => img,
                Err(e) => {
                    log::debug!("compositor: no row icon for '{path}': {e}");
                    return None;
                }
            }
        };
        if cover.is_some() {
            // Crop before resampling so an extreme aspect ratio cannot
            // inflate the intermediate image. Round corners at decode size.
            let edge = img.width().min(img.height());
            if edge == 0 {
                return None;
            }
            let side = edge.min(192);
            let mut art = img
                .crop_imm(
                    (img.width() - edge) / 2,
                    (img.height() - edge) / 2,
                    edge,
                    edge,
                )
                .resize_exact(side, side, image::imageops::FilterType::Triangle)
                .to_rgba8();
            let r = side as f32 * 0.18;
            for (x, y, p) in art.enumerate_pixels_mut() {
                let delta = |i: u32| (r - i.min(side - i - 1) as f32 - 0.5).max(0.);
                let mask = (r + 0.5 - delta(x).hypot(delta(y))).clamp(0., 1.);
                p[3] = (p[3] as f32 * mask).round() as u8;
            }
            return Some(RowIconData {
                rgba: art.into_raw(),
                width: side,
                height: side,
            });
        }
        let edge = if memory {
            CLIPBOARD_DECODE_EDGE
        } else {
            ROW_ICON_DECODE_EDGE
        };
        let img = if img.width() > edge || img.height() > edge {
            img.resize(edge, edge, image::imageops::FilterType::Lanczos3)
        } else {
            img
        };
        let rgba = img.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        Some(RowIconData {
            rgba: rgba.into_raw(),
            width: w,
            height: h,
        })
    })
}

static MEMORY_ICONS: OnceLock<Mutex<HashMap<String, Arc<[u8]>>>> = OnceLock::new();

fn memory_icons() -> &'static Mutex<HashMap<String, Arc<[u8]>>> {
    MEMORY_ICONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Stable key for an in-memory PNG: content hash so identical screenshots
/// share one decode. Never a filesystem path.
#[must_use]
pub(crate) fn memory_icon_key(png_bytes: &[u8]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    png_bytes.hash(&mut hasher);
    format!("{MEMORY_ICON_PREFIX}{:016x}", hasher.finish())
}

/// Register borrowed bytes only when the published-band store lacks the key.
/// Hashing stays with the caller, and copying a large PNG never holds the
/// store lock. A concurrent insert keeps its existing bytes.
pub(crate) fn register_memory_icon_bytes(key: String, png_bytes: &[u8]) {
    if !key.starts_with(MEMORY_ICON_PREFIX) || png_bytes.is_empty() {
        return;
    }
    register_memory_icon_in(memory_icons(), key, || Arc::<[u8]>::from(png_bytes));
}

fn register_memory_icon_in(
    store: &Mutex<HashMap<String, Arc<[u8]>>>,
    key: String,
    make_bytes: impl FnOnce() -> Arc<[u8]>,
) {
    if store.lock_safe().contains_key(&key) {
        return;
    }
    let bytes = make_bytes();
    store.lock_safe().entry(key).or_insert(bytes);
}

fn memory_icon_bytes(key: &str) -> Option<Arc<[u8]>> {
    key.starts_with(MEMORY_ICON_PREFIX)
        .then(|| memory_icons().lock_safe().get(key).cloned())
        .flatten()
}

fn retain_memory_icons(keep: Option<&[Option<String>]>) {
    let mut store = memory_icons().lock_safe();
    match keep {
        None => store.clear(),
        Some(icons) => {
            let wanted: HashSet<&str> = icons.iter().flatten().map(String::as_str).collect();
            store.retain(|key, _| wanted.contains(key.as_str()));
        }
    }
}

/// The band one panel's row icons travel in: the exact rows they belong to,
/// plus the resolved raster paths aligned with them.
struct RowIconBand {
    items: Vec<String>,
    icons: Arc<[Option<String>]>,
}

static ROW_ICON_BAND: Mutex<Option<RowIconBand>> = Mutex::new(None);

/// Publish the row icons of the panel content being pushed this sync.
///
/// Called from the same thread and call stack that hands the overlay to the
/// backend, immediately before it — so the band always describes the payload
/// in flight, never a stale one. `None` (any panel without row icons) clears
/// it. A malformed call — a band not aligned with its rows, one with no icon
/// at all, or an oversized one — publishes nothing, which is the text-only
/// layout: the band fails safe.
pub(crate) fn publish(items: &[String], icons: Option<&[Option<String>]>) {
    let band = icons.and_then(|icons| {
        (icons.len() == items.len()
            && items.len() <= MAX_BAND_ROWS
            && icons.iter().any(Option::is_some))
        .then(|| RowIconBand {
            items: items.to_vec(),
            icons: Arc::from(icons),
        })
    });
    // Drop memory PNGs the new band does not need — a closed clipboard
    // picker must not keep thumbnail copies around after its rows leave.
    retain_memory_icons(band.as_ref().map(|band| band.icons.as_ref()));
    *ROW_ICON_BAND.lock_safe() = band;
}

/// The band's icons, when they provably belong to `items` — the overlay the
/// compositor is receiving. The content match is what lets a synthesized row
/// set (the launcher's direct-command view replaces its rows after the parts
/// were built) fall back to the text-only layout instead of drawing icons
/// next to rows they were never resolved for.
pub(crate) fn icons_for(items: &[String]) -> Option<Arc<[Option<String>]>> {
    let band = ROW_ICON_BAND.lock_safe();
    let band = band.as_ref()?;
    (band.items == items && band.icons.len() == items.len()).then(|| band.icons.clone())
}

/// The placeholder every launcher/switcher window row starts with:
/// FontAwesome 4.7's fa-window-maximize and the two-space gap after it. The
/// window manager always emits it — the band's content match keys on the
/// rows' exact bytes, so they never change — and the compositor strips it
/// from the rasterized text of a row whose real icon is being drawn
/// ([`items_text`]), so the glyph and the icon never show side by side.
pub(crate) const WINDOW_ROW_GLYPH: &str = "\u{f2d0}  ";

pub(super) fn strip_icon_placeholder(text: &str) -> Option<&str> {
    text.strip_prefix(WINDOW_ROW_GLYPH)
        .or_else(|| text.strip_prefix(CLIPBOARD_PNG_GLYPH))
}

/// The items block as it should be rasterized: the plain newline join, except
/// that a row whose real icon is on the GPU this frame — its resolved path
/// has an uploaded texture, per `uploaded` — loses its [`WINDOW_ROW_GLYPH`]
/// prefix, which the drawn icon replaces. A row whose icon is still decoding,
/// remembered as a miss, or never resolved keeps the glyph: the fail-safe
/// placeholder. Without a band this is the plain join, byte for byte, and a
/// row that never carried the prefix always passes through untouched.
pub(crate) fn items_text(
    items: &[String],
    icons: Option<&[Option<String>]>,
    uploaded: impl Fn(&str) -> bool,
) -> String {
    let Some(icons) = icons else {
        return items.join("\n");
    };
    items
        .iter()
        .enumerate()
        .map(
            |(row, text)| match icons.get(row).and_then(Option::as_deref) {
                Some(path) if uploaded(path) => strip_icon_placeholder(text).unwrap_or(text),
                _ => text.as_str(),
            },
        )
        .collect::<Vec<_>>()
        .join("\n")
}

/// A busy pool will free slots as its workers finish. When the OS cannot
/// create a thread there is no such wakeup. Stop that batch, but allow a
/// later panel refresh to retry without treating the images as broken.
enum DecodeBatch {
    Ready,
    Busy,
    Unavailable,
}

impl DecodeBatch {
    /// Whether the next frame should retry this path. At most one failed
    /// admission per batch, even if a large page shares the same limit.
    fn defer(
        &mut self,
        path: &str,
        pending: &mut HashMap<String, mpsc::Receiver<RowIconData>>,
        start: &mut impl FnMut(&str) -> DecodeRequest<RowIconData>,
    ) -> bool {
        match self {
            Self::Busy => return true,
            Self::Unavailable => return false,
            Self::Ready => {}
        }
        if pending.len() < MAX_PENDING {
            match start(path) {
                Ok(Some(receiver)) => {
                    pending.insert(path.to_string(), receiver);
                    return false;
                }
                Err(error) => {
                    log::debug!("could not start row icon worker: {error}");
                    *self = Self::Unavailable;
                    return false;
                }
                Ok(None) => {}
            }
        }
        *self = Self::Busy;
        true
    }
}

/// Decoded row-icon textures plus the in-flight decodes and the remembered
/// misses, keyed by resolved path. `T` is the renderer's texture handle; the
/// policy here never touches GL — uploads and deletes are the compositor's,
/// which is also what makes every transition testable without a context.
pub(crate) struct RowIconCache<T> {
    textures: HashMap<String, T>,
    /// Least-recently-used path first. An explicit order keeps eviction off
    /// `HashMap`'s randomized iteration.
    recency: VecDeque<String>,
    /// In-flight decodes. A dropped receiver turns a superseded worker's send
    /// into a no-op, so clearing or capping never waits on a thread.
    pending: HashMap<String, mpsc::Receiver<RowIconData>>,
    /// Only the current band's paths wait for admission, without threads or pixels.
    deferred: HashSet<String>,
    /// Paths whose decode already failed. Remembered for the life of the
    /// panel: a miss must not be re-decoded on every sync.
    missed: HashSet<String>,
}

impl<T> Default for RowIconCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> RowIconCache<T> {
    pub(crate) fn new() -> Self {
        Self {
            textures: HashMap::new(),
            recency: VecDeque::new(),
            pending: HashMap::new(),
            deferred: HashSet::new(),
            missed: HashSet::new(),
        }
    }

    /// The texture uploaded for `path`, if one landed.
    pub(crate) fn get(&self, path: &str) -> Option<&T> {
        self.textures.get(path)
    }

    /// Whether any decode is still in flight — the render loop's reason to
    /// keep polling frames coming, the side preview's wake-up pattern.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.deferred.is_empty()
    }

    /// Start decodes for the wanted paths the cache has no answer for. A
    /// cached texture or an in-flight decode is just marked recent; a
    /// remembered miss is left alone. Wanted rows are touched so a row on
    /// screen is never the eviction candidate.
    pub(crate) fn sync(&mut self, icons: &[Option<String>]) {
        self.sync_with(icons, decode_async);
    }

    fn sync_with(
        &mut self,
        icons: &[Option<String>],
        mut start: impl FnMut(&str) -> DecodeRequest<RowIconData>,
    ) {
        let icons = &icons[..icons.len().min(MAX_BAND_ROWS)];
        // An old page must not consume all admission slots. Its admitted
        // decodes can still warm the cache, but only up to the space left
        // after reserving a texture for each currently visible icon.
        self.deferred
            .retain(|path| icons.iter().flatten().any(|icon| icon == path));
        if self.pending.len() + icons.len() > MAX_TEXTURES {
            let visible: HashSet<_> = icons.iter().flatten().collect();
            let mut spare = MAX_TEXTURES.saturating_sub(visible.len());
            self.pending.retain(|path, _| {
                if visible.contains(path) {
                    return true;
                }
                let keep = spare > 0;
                spare = spare.saturating_sub(1);
                keep
            });
        }

        let mut batch = DecodeBatch::Ready;
        for path in icons.iter().flatten() {
            let path = path.as_str();
            if self.textures.contains_key(path) {
                self.touch(path);
                continue;
            }
            if self.missed.contains(path)
                || self.pending.contains_key(path)
                || self.deferred.contains(path)
            {
                continue;
            }
            if batch.defer(path, &mut self.pending, &mut start) {
                self.deferred.insert(path.to_string());
            }
        }
    }

    /// Collect the decodes that finished since the last poll. A worker that
    /// finished without sending — the unreadable or undecodable file — joins
    /// `missed` and is not retried while this panel lives.
    pub(crate) fn drain_completed(&mut self) -> Vec<(String, RowIconData)> {
        let mut completed = Vec::new();
        let mut failed = Vec::new();
        self.pending.retain(|path, rx| match rx.try_recv() {
            Ok(data) => {
                completed.push((path.clone(), data));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => {
                failed.push(path.clone());
                false
            }
        });
        for path in failed {
            if self.missed.len() < MAX_MISSES {
                self.missed.insert(path);
            }
        }
        self.retry_deferred(decode_async);
        completed
    }

    fn retry_deferred(&mut self, mut start: impl FnMut(&str) -> DecodeRequest<RowIconData>) {
        let mut batch = DecodeBatch::Ready;
        self.deferred
            .retain(|path| batch.defer(path, &mut self.pending, &mut start));
    }

    /// Remember that `path` never decoded. For the failures only the renderer
    /// can see: an upload that the GL side refused.
    pub(crate) fn mark_missed(&mut self, path: &str) {
        if self.missed.len() < MAX_MISSES {
            self.missed.insert(path.to_string());
        }
    }

    /// The path an insert of `new_path` would evict right now, mirroring
    /// [`insert_texture`](Self::insert_texture)'s policy: a path already
    /// cached is replaced in place (nothing is evicted), and past
    /// [`MAX_TEXTURES`] the least-recently-used entry goes. The compositor
    /// asks before inserting so that a visible row losing its icon can have
    /// its text re-rasterized with the generic glyph back.
    pub(crate) fn eviction_candidate(&self, new_path: &str) -> Option<&str> {
        if self.textures.contains_key(new_path) || self.textures.len() < MAX_TEXTURES {
            return None;
        }
        self.recency.front().map(String::as_str)
    }

    /// Install an uploaded texture, evicting the least-recently-used one past
    /// [`MAX_TEXTURES`]. The evicted (or defensively replaced) handle goes back
    /// to the caller, whose GL context deletes it.
    pub(crate) fn insert_texture(&mut self, path: String, texture: T) -> Option<T> {
        // Requests are deduplicated, so a decode lands on an empty slot; if
        // one ever did replace, the orphan is still handed back for deletion.
        if let Some(old) = self.textures.insert(path.clone(), texture) {
            self.touch(&path);
            return Some(old);
        }
        self.recency.push_back(path);
        if self.textures.len() > MAX_TEXTURES {
            let oldest = self
                .recency
                .pop_front()
                .expect("a full icon cache has an eviction candidate");
            return self.textures.remove(&oldest);
        }
        None
    }

    /// Empty the cache, returning every texture handle for the caller to
    /// delete (or retire until a GL context exists). Dropping the receivers
    /// makes in-flight workers' sends land nowhere; the misses go with the
    /// panel they were remembered for, so a next panel self-heals an icon
    /// that appeared in the meantime.
    pub(crate) fn clear(&mut self) -> Vec<T> {
        self.pending.clear();
        self.deferred.clear();
        self.missed.clear();
        self.recency.clear();
        self.textures.drain().map(|(_, texture)| texture).collect()
    }

    fn touch(&mut self, path: &str) {
        let Some(position) = self.recency.iter().position(|cached| cached == path) else {
            return;
        };
        let key = self
            .recency
            .remove(position)
            .expect("the recorded icon cache position exists");
        self.recency.push_back(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> RowIconData {
        RowIconData {
            rgba: vec![0; 4],
            width: 1,
            height: 1,
        }
    }

    fn strings(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| row.to_string()).collect()
    }

    /// The band is one process-wide slot, so the tests that publish one must
    /// not run concurrently — a parallel clear would pull another test's
    /// fixture from under its assertion.
    static BAND_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn admission_precedes_thread_creation_and_survives_abandoned_receivers() {
        let gate = Box::leak(Box::new(Mutex::new(1)));
        let (release, wait) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let receiver = spawn_decode(gate, move || {
            wait.recv().unwrap();
            finished.send(()).unwrap();
            Some(1_u32)
        })
        .unwrap()
        .unwrap();
        drop(receiver); // Closing a panel does not release a running decode.
        for _ in 0..100 {
            assert!(spawn_decode(gate, || Some(2_u32)).unwrap().is_none());
        }
        release.send(()).unwrap();
        done.recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while *gate.lock_safe() != 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let next = spawn_decode(gate, || Some(3_u32)).unwrap().unwrap();
        assert_eq!(
            next.recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            3
        );
    }

    #[test]
    fn deferred_requests_keep_polling_retry_and_clear_without_an_overlay_update() {
        let mut cache = RowIconCache::<u32>::new();
        cache.deferred.insert("/icons/later.png".into());
        assert!(cache.has_pending());
        cache.retry_deferred(|_| Ok(None));
        assert_eq!(cache.deferred.len(), 1);
        let mut senders = Vec::new();
        cache.retry_deferred(|_| {
            let (tx, rx) = mpsc::channel();
            senders.push(tx);
            Ok(Some(rx))
        });
        assert!(cache.deferred.is_empty());
        assert_eq!(cache.pending.len(), 1);
        senders[0].send(data()).unwrap();
        assert_eq!(cache.drain_completed().len(), 1);
        assert!(!cache.has_pending());
        cache.deferred.insert("/icons/abandoned.png".into());
        cache.clear();
        assert!(!cache.has_pending());
    }

    #[test]
    fn a_published_band_is_handed_out_only_for_its_own_rows() {
        let _serial = BAND_TESTS.lock_safe();
        let items = strings(&["Firefox", "Terminal"]);
        let icons = vec![Some("/icons/firefox.png".to_string()), None];
        publish(&items, Some(&icons));

        let band = icons_for(&items).expect("the band matches the rows it came with");
        assert_eq!(band.as_ref(), icons.as_slice());
        // Same length, different content: no match.
        assert!(icons_for(&strings(&["Firefox", "Files"])).is_none());
        // A prefix is not the panel either.
        assert!(icons_for(&strings(&["Firefox"])).is_none());
    }

    #[test]
    fn panels_without_icons_clear_the_band() {
        let _serial = BAND_TESTS.lock_safe();
        let items = strings(&["Firefox"]);
        publish(&items, Some(&[Some("/icons/firefox.png".to_string())]));
        publish(&items, None);
        assert!(icons_for(&items).is_none());
    }

    #[test]
    fn malformed_bands_publish_nothing() {
        let _serial = BAND_TESTS.lock_safe();
        let items = strings(&["Firefox", "Terminal"]);
        // An icon vec that does not align with the rows.
        publish(&items, Some(&[Some("/icons/firefox.png".to_string())]));
        assert!(icons_for(&items).is_none());
        // All misses: nothing to draw, nothing to reserve.
        publish(&items, Some(&[None, None]));
        assert!(icons_for(&items).is_none());
        // Beyond the row bound.
        let long = strings(&["row"; MAX_BAND_ROWS + 1]);
        let long_icons = vec![Some("/icons/a.png".to_string()); MAX_BAND_ROWS + 1];
        publish(&long, Some(&long_icons));
        assert!(icons_for(&long).is_none());
    }

    #[test]
    fn a_sync_requests_only_what_it_has_no_answer_for() {
        let mut cache = RowIconCache::<u32>::new();
        let want = vec![Some("/icons/a.png".to_string()), None];
        cache.sync(&want);
        assert_eq!(cache.pending.len() + cache.deferred.len(), 1);
        // A repeated sync does not duplicate the in-flight decode.
        cache.sync(&want);
        assert_eq!(cache.pending.len() + cache.deferred.len(), 1);

        // Once uploaded, the texture short-circuits later syncs.
        cache.pending.clear();
        cache.deferred.clear();
        assert!(cache.insert_texture("/icons/a.png".into(), 7).is_none());
        cache.sync(&want);
        assert!(cache.pending.is_empty());
        assert_eq!(cache.get("/icons/a.png"), Some(&7));
    }

    #[test]
    fn a_finished_decode_lands_and_a_failed_one_is_remembered() {
        let mut cache = RowIconCache::<u32>::new();
        let (tx, rx) = mpsc::channel();
        tx.send(data()).unwrap();
        cache.pending.insert("/icons/ok.png".into(), rx);
        let (tx, rx) = mpsc::channel::<RowIconData>();
        cache.pending.insert("/icons/gone.png".into(), rx);
        drop(tx); // the worker that never sends

        let completed = cache.drain_completed();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].0, "/icons/ok.png");
        assert!(cache.pending.is_empty());
        assert!(cache.missed.contains("/icons/gone.png"));

        // The miss is an answer: wanting the row again starts no new decode.
        cache.sync(&[Some("/icons/gone.png".to_string())]);
        assert!(cache.pending.is_empty());
    }

    #[test]
    fn the_texture_cache_is_bounded_and_evicts_least_recent_first() {
        let mut cache = RowIconCache::<u32>::new();
        for index in 0..MAX_TEXTURES {
            assert!(
                cache
                    .insert_texture(format!("/icons/{index}.png"), index as u32)
                    .is_none()
            );
        }
        // Watching row 0 again makes it the hottest entry.
        cache.sync(&[Some("/icons/0.png".to_string())]);
        let evicted = cache.insert_texture("/icons/new.png".into(), 10_000);
        assert_eq!(
            evicted,
            Some(1),
            "row 1 was the coldest once row 0 was reused"
        );
        assert!(cache.get("/icons/1.png").is_none());
        assert_eq!(cache.get("/icons/0.png"), Some(&0));
        assert_eq!(cache.get("/icons/new.png"), Some(&10_000));
        assert_eq!(cache.textures.len(), MAX_TEXTURES);
    }

    #[test]
    fn a_full_decode_queue_drains_without_another_overlay_update() {
        let mut cache = RowIconCache::<u32>::new();
        let mut senders = Vec::new();
        for index in 0..MAX_PENDING {
            let (tx, rx) = mpsc::channel::<RowIconData>();
            senders.push(tx);
            cache.pending.insert(format!("/icons/p{index}.png"), rx);
        }
        cache.sync(&[Some("/icons/overflow.png".to_string())]);
        assert!(!cache.pending.contains_key("/icons/overflow.png"));
        assert!(cache.deferred.contains("/icons/overflow.png"));
        cache.retry_deferred(|_| panic!("no receiver slot available"));
        cache.pending.remove("/icons/p0.png");
        cache.retry_deferred(|_| {
            let (tx, rx) = mpsc::channel();
            senders.push(tx);
            Ok(Some(rx))
        });
        assert!(cache.pending.contains_key("/icons/overflow.png"));
        assert_eq!(cache.pending.len(), MAX_PENDING);
        assert!(cache.deferred.is_empty());
    }

    fn page(index: usize, rows: usize) -> Vec<Option<String>> {
        (0..rows)
            .map(|row| Some(format!("/icons/{index}/{row}")))
            .collect()
    }

    fn decoded() -> mpsc::Receiver<RowIconData> {
        let (tx, rx) = mpsc::channel();
        tx.send(data()).unwrap();
        rx
    }

    #[test]
    fn rapid_page_changes_keep_admitted_work_and_load_every_final_row() {
        // Seven Page Downs in the twelve-row launcher used to leave all
        // twelve visible icons missing until another keyboard event.
        for (rows, pages) in [(8, 5), (12, 7), (28, 16)] {
            let mut cache = RowIconCache::new();
            let first = page(0, rows);
            let mut slots = 4usize;
            cache.sync_with(&first, |_| {
                let Some(left) = slots.checked_sub(1) else {
                    return Ok(None);
                };
                slots = left;
                Ok(Some(decoded()))
            });
            assert_eq!((cache.pending.len(), cache.deferred.len()), (4, rows - 4));
            for index in 1..=pages {
                let visible = page(index, rows);
                let mut attempts = 0;
                cache.sync_with(&visible, |_| {
                    attempts += 1;
                    Ok(None)
                });
                assert_eq!(attempts, 1);
                assert_eq!(cache.deferred.len(), rows);
                assert!(
                    visible
                        .iter()
                        .flatten()
                        .all(|path| cache.deferred.contains(path))
                );
            }

            cache.retry_deferred(|_| Ok(Some(decoded())));
            for (path, _) in cache.drain_completed() {
                cache.insert_texture(path, ());
            }
            assert!(!cache.has_pending());
            assert_eq!(cache.textures.len(), rows + 4);
            let last = page(pages, rows);
            for path in first[..4].iter().chain(&last).flatten() {
                assert!(cache.get(path).is_some(), "missing {path}");
            }
        }
    }

    #[test]
    fn failed_icon_worker_creation_stops_polling_and_can_retry_on_refresh() {
        let mut cache = RowIconCache::<u32>::new();
        let icons = page(0, 12);
        for deferred in [false, true] {
            let mut failed = 0;
            let unavailable = |_: &str| {
                failed += 1;
                Err(std::io::ErrorKind::WouldBlock.into())
            };
            if deferred {
                cache.sync_with(&icons, |_| Ok(None));
                assert!(cache.has_pending());
                cache.retry_deferred(unavailable);
            } else {
                cache.sync_with(&icons, unavailable);
            }
            assert_eq!(failed, 1);
            assert!(!cache.has_pending());
            assert!(cache.missed.is_empty());
            cache.sync_with(&icons, |_| Ok(Some(decoded())));
            assert_eq!(cache.drain_completed().len(), icons.len());
        }
    }

    #[test]
    fn an_empty_band_leaves_only_admitted_work() {
        let mut cache = RowIconCache::<u32>::new();
        let mut slot = Some(decoded());
        cache.sync_with(&page(0, 12), |_| Ok(slot.take()));
        assert_eq!(cache.deferred.len(), 11);

        cache.sync(&[]);
        assert!(cache.deferred.is_empty());
        assert_eq!(cache.drain_completed().len(), 1);
        assert!(!cache.has_pending());
    }

    #[test]
    fn previous_page_results_never_evict_a_visible_texture() {
        let mut cache = RowIconCache::new();
        let visible = page(1, MAX_TEXTURES - 16);
        for path in visible.iter().take(MAX_TEXTURES - 32).flatten() {
            cache.insert_texture(path.clone(), ());
        }
        cache.sync_with(&page(0, MAX_PENDING), |_| Ok(Some(decoded())));
        // Empty and duplicated rows don't require their own textures.
        let mut repeated = vec![visible[0].clone(); MAX_BAND_ROWS];
        repeated[1] = None;
        cache.sync_with(&repeated, |_| panic!("already cached"));
        assert_eq!(cache.pending.len(), MAX_PENDING);

        cache.sync_with(&visible, |_| Ok(Some(decoded())));
        assert_eq!(cache.pending.len(), MAX_PENDING);
        for (path, _) in cache.drain_completed() {
            cache.insert_texture(path, ());
        }
        assert_eq!(cache.textures.len(), MAX_TEXTURES);
        assert!(
            visible
                .iter()
                .flatten()
                .all(|path| cache.get(path).is_some())
        );
    }

    #[test]
    fn clearing_hands_every_texture_back_and_forgets_the_rest() {
        let mut cache = RowIconCache::<u32>::new();
        cache.insert_texture("/icons/a.png".into(), 1);
        cache.insert_texture("/icons/b.png".into(), 2);
        let (_tx, rx) = mpsc::channel::<RowIconData>();
        cache.pending.insert("/icons/c.png".into(), rx);
        cache.mark_missed("/icons/d.png");

        let mut freed = cache.clear();
        freed.sort_unstable();
        assert_eq!(freed, vec![1, 2]);
        assert!(cache.textures.is_empty());
        assert!(!cache.has_pending());
        assert!(cache.missed.is_empty());
        assert!(cache.recency.is_empty());
    }

    #[test]
    fn an_uploaded_replacement_returns_the_orphan() {
        let mut cache = RowIconCache::<u32>::new();
        assert!(cache.insert_texture("/icons/a.png".into(), 1).is_none());
        assert_eq!(cache.insert_texture("/icons/a.png".into(), 2), Some(1));
        assert_eq!(cache.get("/icons/a.png"), Some(&2));
    }

    #[test]
    fn the_eviction_candidate_is_the_path_an_insert_would_evict() {
        let mut cache = RowIconCache::<u32>::new();
        for index in 0..MAX_TEXTURES {
            // Room left: an insert evicts nothing, and the candidate says so.
            assert!(cache.eviction_candidate("/icons/q.png").is_none());
            assert!(
                cache
                    .insert_texture(format!("/icons/{index}.png"), index as u32)
                    .is_none()
            );
        }
        // Full: the next new path evicts the coldest entry, named in advance.
        assert_eq!(
            cache.eviction_candidate("/icons/new.png"),
            Some("/icons/0.png")
        );
        assert_eq!(
            cache.insert_texture("/icons/new.png".into(), 10_000),
            Some(0)
        );
        // Replacing a cached path evicts nothing, and the candidate agrees.
        assert!(cache.eviction_candidate("/icons/new.png").is_none());
        assert_eq!(
            cache.insert_texture("/icons/new.png".into(), 10_001),
            Some(10_000)
        );
    }

    #[test]
    fn a_row_with_an_uploaded_icon_loses_the_generic_glyph() {
        let items = strings(&[
            &format!("{WINDOW_ROW_GLYPH}Firefox"),
            &format!("{WINDOW_ROW_GLYPH}Terminal"),
        ]);
        let icons = vec![
            Some("/icons/firefox.png".to_string()),
            Some("/icons/terminal.png".to_string()),
        ];
        // Only the first row's texture is uploaded: only its glyph is stripped.
        let text = items_text(&items, Some(&icons), |path| path == "/icons/firefox.png");
        assert_eq!(text, format!("Firefox\n{WINDOW_ROW_GLYPH}Terminal"));
    }

    #[test]
    fn rows_without_an_uploaded_icon_keep_the_glyph() {
        let items = strings(&[&format!("{WINDOW_ROW_GLYPH}Firefox")]);
        // Still decoding (a path, no texture yet) and never resolved (no path
        // at all) both keep the placeholder.
        for icons in [vec![Some("/icons/firefox.png".to_string())], vec![None]] {
            let text = items_text(&items, Some(&icons), |_| false);
            assert_eq!(text, items[0]);
        }
    }

    #[test]
    fn a_panel_without_an_icon_band_joins_byte_for_byte() {
        let items = strings(&[&format!("{WINDOW_ROW_GLYPH}Firefox"), "Plain row"]);
        // Even an always-true `uploaded` is never consulted without a band.
        assert_eq!(items_text(&items, None, |_| true), items.join("\n"));
    }

    #[test]
    fn rows_that_never_carried_the_glyph_pass_through_untouched() {
        // Application rows have no prefix to strip, uploaded icon or not.
        let items = strings(&["Firefox", "Terminal  \u{f120}"]);
        let icons = vec![
            Some("/icons/firefox.png".to_string()),
            Some("/icons/terminal.png".to_string()),
        ];
        assert_eq!(items_text(&items, Some(&icons), |_| true), items.join("\n"));
    }

    #[test]
    fn an_uploaded_clipboard_png_glyph_is_stripped_like_a_window_glyph() {
        let items = strings(&[&format!("{CLIPBOARD_PNG_GLYPH}1  PNG 10×10  24B")]);
        let icons = vec![Some("jwm-mem:abc".into())];
        let text = items_text(&items, Some(&icons), |_| true);
        assert_eq!(text, "1  PNG 10×10  24B");
        let text = items_text(&items, Some(&icons), |_| false);
        assert_eq!(text, items.join("\n"), "pending decode keeps the glyph");
    }

    #[test]
    fn memory_icon_cache_hits_do_not_construct_payloads() {
        let store = Mutex::new(HashMap::new());
        let key = memory_icon_key(b"png bytes");
        let bytes = Arc::<[u8]>::from(&b"png bytes"[..]);
        let mut copies = 0;
        register_memory_icon_in(&store, key.clone(), || {
            assert!(
                store.try_lock().is_ok(),
                "payload construction must not hold the store lock"
            );
            copies += 1;
            bytes.clone()
        });
        for _ in 0..50 {
            register_memory_icon_in(&store, key.clone(), || {
                panic!("cached bytes must not be copied")
            });
        }
        assert_eq!(copies, 1);
        assert!(Arc::ptr_eq(&bytes, &store.lock_safe()[&key]));
        store.lock_safe().clear();
        register_memory_icon_in(&store, key.clone(), || {
            copies += 1;
            bytes.clone()
        });
        assert_eq!(copies, 2, "eviction must permit registration again");
        assert!(Arc::ptr_eq(&bytes, &store.lock_safe()[&key]));
    }

    #[test]
    fn memory_icon_concurrent_registration_keeps_existing_payload() {
        let store = Arc::new(Mutex::new(HashMap::new()));
        let key = memory_icon_key(b"png bytes");
        let existing = Arc::<[u8]>::from(&b"existing"[..]);
        register_memory_icon_in(&store, key.clone(), || {
            assert!(store.try_lock().is_ok(), "copy runs outside the store lock");
            // Complete another writer's insertion between the first lookup
            // and publication. A join makes the interleaving deterministic.
            let other_store = store.clone();
            let other_key = key.clone();
            let other_bytes = existing.clone();
            std::thread::spawn(move || {
                register_memory_icon_in(&other_store, other_key, || other_bytes);
            })
            .join()
            .unwrap();
            Arc::<[u8]>::from(&b"candidate"[..])
        });
        assert!(Arc::ptr_eq(&existing, &store.lock_safe()[&key]));
    }

    #[test]
    fn memory_icon_keys_are_stable_for_identical_bytes() {
        let png = b"\x89PNG\r\n\x1a\nnot-a-real-png";
        let key = memory_icon_key(png);
        assert!(key.starts_with(MEMORY_ICON_PREFIX));
        assert_eq!(key, memory_icon_key(png));

        // The store is process-global and every `publish` anywhere in the
        // suite clears it, so the round trip is taken under one lock: a
        // publish landing between a register and the read back would fail
        // this for a reason that has nothing to do with icon keys. What
        // `register_memory_icon_bytes` does with an accepted key is exactly this
        // insert.
        {
            let mut store = memory_icons().lock_safe();
            store
                .entry(key.clone())
                .or_insert_with(|| Arc::<[u8]>::from(png.as_slice()));
            assert_eq!(store.get(&key).map(|bytes| &**bytes), Some(png.as_slice()));
        }

        // Absence is safe to assert through the public path: a concurrent
        // publish only ever drops more.
        retain_memory_icons(None);
        assert!(memory_icon_bytes(&key).is_none());

        // And the guards keep junk out of the store in the first place.
        register_memory_icon_bytes("not-a-memory-key".into(), png.as_slice());
        register_memory_icon_bytes(key.clone(), &[]);
        let store = memory_icons().lock_safe();
        assert!(!store.contains_key("not-a-memory-key"));
        assert!(!store.contains_key(&key));
    }
}
