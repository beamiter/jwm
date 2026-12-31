//! One latest-query worker per open photo search, with a versioned session cache.
use super::{ImageNotifier, metadata::ReadSlot, open_image_file, verify_image_source, worker};
use crate::editor::Editor;
use jwm_content_core::FileVersion;
#[cfg(test)]
mod bench;
mod cache;
mod index;
#[cfg(test)]
mod regression;
use cache::IndexedByteCache;
use jwm_content_metadata::{ColorProfile, PhotoMetadata};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_ROWS: usize = 512;
const MAX_QUERY_CHARS: usize = 256;
const DEBOUNCE: Duration = Duration::from_millis(80);
const UPDATE: Duration = Duration::from_millis(65);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Any,
    Name,
    Camera,
    Lens,
    Date,
    Gps,
    Icc,
}

struct Term {
    required: u64,
    field: Field,
    value: String,
}

fn terms(query: &str) -> Vec<Term> {
    query
        .to_lowercase()
        .split_whitespace()
        .map(|word| {
            let (field, value) = match word.split_once(':') {
                Some(("name", rest)) => (Field::Name, rest),
                Some(("camera", rest)) => (Field::Camera, rest),
                Some(("lens", rest)) => (Field::Lens, rest),
                Some(("date", rest)) => (Field::Date, rest),
                Some(("gps", rest)) => (Field::Gps, rest),
                Some(("icc", rest)) => (Field::Icc, rest),
                _ => (Field::Any, word),
            };
            Term {
                required: index::required(field, value),
                field,
                value: value.to_owned(),
            }
        })
        .collect()
}

struct Fields {
    camera: String,
    lens: String,
    date: String,
    gps: String,
    icc: String,
    summary: String,
}

impl From<PhotoMetadata> for Fields {
    fn from(photo: PhotoMetadata) -> Self {
        let folded = |value: Option<String>| value.unwrap_or_default().to_lowercase();
        let summary = [&photo.camera, &photo.lens, &photo.captured_at]
            .into_iter()
            .filter_map(Option::as_deref)
            .collect::<Vec<_>>()
            .join(" · ");
        Self {
            camera: folded(photo.camera),
            lens: folded(photo.lens),
            date: folded(photo.captured_at),
            gps: photo
                .location
                .map_or_else(String::new, |(lat, lon)| format!("{lat:.6},{lon:.6}")),
            icc: match photo.color_profile {
                ColorProfile::Embedded { color_space, .. } => color_space.to_lowercase(),
                _ => String::new(),
            },
            summary,
        }
    }
}

impl Fields {
    fn matches(&self, term: &Term) -> bool {
        if term.value.is_empty() {
            return false;
        }
        let values = [&self.camera, &self.lens, &self.date, &self.gps, &self.icc];
        let contains = |value: &String| value.contains(&term.value);
        match term.field {
            Field::Any => values.into_iter().any(contains),
            Field::Name => false,
            Field::Camera => contains(&self.camera),
            Field::Lens => contains(&self.lens),
            Field::Date => contains(&self.date),
            Field::Gps if term.value == "yes" => !self.gps.is_empty(),
            Field::Gps => contains(&self.gps),
            Field::Icc if term.value == "yes" => !self.icc.is_empty(),
            Field::Icc => contains(&self.icc),
        }
    }

    fn bytes(&self) -> usize {
        [
            &self.camera,
            &self.lens,
            &self.date,
            &self.gps,
            &self.icc,
            &self.summary,
        ]
        .into_iter()
        .map(String::capacity)
        .sum::<usize>()
            + std::mem::size_of::<(FileVersion, Self)>()
    }
}

pub(super) struct Cache(Mutex<IndexedByteCache<FileVersion, Arc<Fields>>>);

impl Cache {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(IndexedByteCache::new(
            4 * 1024 * 1024,
            4096,
        ))))
    }

    fn get(&self, version: FileVersion) -> Option<Arc<Fields>> {
        let mut cache = self.0.lock().ok()?;
        cache.get(version).cloned()
    }

    fn put(&self, version: FileVersion, fields: &Arc<Fields>) {
        if let Ok(mut cache) = self.0.lock() {
            cache.insert(version, Arc::clone(fields), fields.bytes());
        }
    }
}

#[derive(Clone)]
pub(crate) struct PhotoHit {
    pub index: usize,
    pub title: String,
    pub summary: String,
    pub(super) version: FileVersion,
}

struct Request {
    revision: u64,
    query: Vec<Term>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Controller {
    closed: bool,
    pending: Option<Request>,
}

#[derive(Default)]
struct Mailbox {
    controller: Mutex<Controller>,
    wake: Condvar,
    reply: Mutex<Option<SearchResult>>,
}

#[derive(Clone, Default)]
struct SearchResult {
    revision: u64,
    scanned: usize,
    matches: usize,
    unavailable: usize,
    cache_hits: usize,
    metadata_skipped: usize,
    rows: Vec<PhotoHit>,
}

fn ui_name(path: &Path) -> Cow<'_, str> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let has_control = if name.is_ascii() {
        name.bytes().any(|byte| byte.is_ascii_control())
    } else {
        name.chars().any(char::is_control)
    };
    if has_control {
        Cow::Owned(
            name.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
        )
    } else {
        name
    }
}

fn folded_name(title: &str) -> Cow<'_, str> {
    if title.is_ascii() {
        if title.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(title.to_ascii_lowercase())
        } else {
            Cow::Borrowed(title)
        }
    } else {
        // Preserve whole-string Unicode lowercase, including contextual sigma.
        Cow::Owned(title.to_lowercase())
    }
}

// Names are scoped to one immutable path array. Never carry a position
// or a negative from a previous dialog into a new directory snapshot.
struct Scope<'a> {
    paths: &'a [PathBuf],
    cache: &'a Cache,
    names: Option<index::Names>,
    metadata: index::Metadata,
}

impl<'a> Scope<'a> {
    fn new(paths: &'a [PathBuf], cache: &'a Cache) -> Self {
        Self {
            paths,
            cache,
            names: None,
            metadata: index::Metadata::default(),
        }
    }

    fn scan(&mut self, request: &Request, mut publish: impl FnMut(&SearchResult)) {
        let paths = self.paths;
        let mut result = SearchResult {
            revision: request.revision,
            ..SearchResult::default()
        };
        if request.cancelled.load(Ordering::Relaxed) {
            return;
        }
        if request.query.iter().any(|term| term.value.is_empty()) {
            result.scanned = paths.len();
            publish_complete(request, &result, publish);
            return;
        }

        let previous = self.names.as_ref().filter(|old| old.covers(&request.query));
        let mut next = index::Names::new(&request.query, paths.len());
        let all = if previous.is_some() { 0 } else { paths.len() };
        let indices = previous
            .into_iter()
            .flat_map(index::Names::indices)
            .chain(0..all);
        let probe = request
            .query
            .iter()
            .find(|t| t.field == Field::Name)
            .map(|t| t.value.as_bytes());
        let mut last = Instant::now();
        for i in indices {
            if request.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if last.elapsed() >= UPDATE && result.scanned > 0 {
                publish(&result);
                last = Instant::now();
            }
            result.scanned = i + 1;
            let path = &paths[i];
            if probe.is_some_and(|needle| ascii_miss(path, needle)) {
                continue;
            }
            let title = ui_name(path);
            let name = folded_name(&title);
            if request
                .query
                .iter()
                .any(|t| t.field == Field::Name && !name.contains(&t.value))
            {
                continue;
            }
            // Include unreadable paths, failed metadata predicates and
            // every match beyond MAX_ROWS. All can matter next time.
            if let Some(set) = &mut next {
                set.record(i);
            }
            let needed = request.query.iter().filter(|t| match t.field {
                Field::Name => false,
                Field::Any => !name.contains(&t.value),
                _ => true,
            });
            match examine(
                (i, path),
                &request.cancelled,
                self.cache,
                &mut self.metadata,
                needed,
                &mut result,
            ) {
                Ok(Some((version, summary))) => {
                    result.matches += 1;
                    if result.rows.len() < MAX_ROWS {
                        result.rows.push(PhotoHit {
                            index: i,
                            title: title.into_owned(),
                            summary,
                            version,
                        });
                    }
                }
                Ok(None) => (),
                Err(_) => result.unavailable += 1,
            }
        }
        if !request.cancelled.load(Ordering::Relaxed) {
            if next.is_some() {
                self.names = next;
            }
            result.scanned = paths.len();
            publish_complete(request, &result, publish);
        }
    }
}

// Only a rejection filter. Even a match in a parent component gets the
// normal basename check. Control replacement only introduces spaces, which
// cannot appear in the nonempty, whitespace-delimited needle.
fn ascii_miss(path: &Path, needle: &[u8]) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    raw.is_ascii()
        && !raw
            .windows(needle.len())
            .any(|w| w[0].eq_ignore_ascii_case(&needle[0]) && w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
fn scan(paths: &[PathBuf], cache: &Cache, request: &Request, publish: impl FnMut(&SearchResult)) {
    Scope::new(paths, cache).scan(request, publish);
}

fn publish_complete(
    request: &Request,
    result: &SearchResult,
    mut publish: impl FnMut(&SearchResult),
) {
    if !request.cancelled.load(Ordering::Relaxed) {
        if std::env::var_os("JWM_PHOTO_SEARCH_TRACE").is_some_and(|value| value == "1") {
            eprintln!(
                "JWM_PHOTO_SEARCH revision={} scanned={} matches={} cache_hits={} unavailable={} metadata_skipped={}",
                result.revision,
                result.scanned,
                result.matches,
                result.cache_hits,
                result.unavailable,
                result.metadata_skipped
            );
        }
        publish(result);
    }
}

fn examine<'a>(
    (i, path): (usize, &Path),
    cancelled: &AtomicBool,
    cache: &Cache,
    metadata: &mut index::Metadata,
    mut needed: impl Iterator<Item = &'a Term> + Clone,
    result: &mut SearchResult,
) -> Result<Option<(FileVersion, String)>, String> {
    let (source, version) = open_image_file(path)?;
    let Some(first) = needed.next() else {
        return Ok(Some((version, String::new())));
    };
    if let Some(mask) = metadata.get(i, version)
        && (first.required & !mask != 0 || needed.clone().any(|t| t.required & !mask != 0))
    {
        verify_image_source(&source, path, version)?;
        result.metadata_skipped += 1;
        return Ok(None);
    }
    let fields = match cache.get(version) {
        Some(fields) => {
            verify_image_source(&source, path, version)?;
            result.cache_hits += 1;
            fields
        }
        None => {
            let fields = Arc::new(Fields::from(worker::metadata_from_source(
                &source, version, cancelled,
            )?));
            verify_image_source(&source, path, version)?;
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            cache.put(version, &fields);
            fields
        }
    };
    metadata.record(i, version, &fields);
    Ok(
        (fields.matches(first) && needed.all(|term| fields.matches(term)))
            .then(|| (version, fields.summary.clone())),
    )
}

pub(crate) struct PhotoSearch {
    pub query: Editor,
    pub rows: Vec<PhotoHit>,
    pub session: u64,
    pub selected: usize,
    pub offset: usize,
    pub page_size: usize,
    pub(super) paths: Arc<[PathBuf]>,
    mailbox: Arc<Mailbox>,
    cancel: Arc<AtomicBool>,
    matches: usize,
    scanned: usize,
    unavailable: usize,
    query_too_long: bool,
}

impl PhotoSearch {
    pub(super) fn new(
        paths: Arc<[PathBuf]>,
        cache: Arc<Cache>,
        session: u64,
        ready: ImageNotifier,
    ) -> Result<Self, String> {
        let slot = ReadSlot::acquire()?;
        let mailbox = Arc::new(Mailbox::default());
        let inbox = mailbox.clone();
        let sources = paths.clone();
        std::thread::Builder::new()
            .name("jwm-photo-search".into())
            .spawn(move || {
                let _slot = slot;
                let mut scope = Scope::new(&sources, &cache);
                loop {
                    let mut controller = inbox
                        .wake
                        .wait_while(inbox.controller.lock().unwrap(), |state| {
                            !state.closed && state.pending.is_none()
                        })
                        .unwrap();
                    if controller.closed {
                        return;
                    }
                    let request = controller.pending.take().unwrap();
                    if !request.query.is_empty() {
                        let (state, _) = inbox
                            .wake
                            .wait_timeout_while(controller, DEBOUNCE, |state| {
                                !state.closed
                                    && state.pending.is_none()
                                    && !request.cancelled.load(Ordering::Relaxed)
                            })
                            .unwrap();
                        controller = state;
                    }
                    drop(controller);
                    scope.scan(&request, |result| {
                        let next = result.clone();
                        let previous = {
                            let mut reply = inbox.reply.lock().unwrap();
                            if request.cancelled.load(Ordering::Relaxed) {
                                return;
                            }
                            reply.replace(next)
                        };
                        // Release old rows outside the UI's lock. An unread
                        // result already has a wake in flight.
                        if previous.is_none() {
                            ready.notify();
                        }
                    });
                }
            })
            .map_err(|error| error.to_string())?;
        let mut view = Self {
            query: Editor::default(),
            rows: Vec::new(),
            session,
            selected: 0,
            offset: 0,
            page_size: 1,
            paths,
            mailbox,
            cancel: Arc::new(AtomicBool::new(false)),
            matches: 0,
            scanned: 0,
            unavailable: 0,
            query_too_long: false,
        };
        view.refresh();
        Ok(view)
    }

    pub(crate) fn refresh(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.mailbox.reply.lock().unwrap().take();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.offset = 0;
        self.selected = 0;
        self.rows.clear();
        self.scanned = 0;
        self.matches = 0;
        self.unavailable = 0;
        self.query_too_long =
            self.query.text.chars().take(MAX_QUERY_CHARS + 1).count() > MAX_QUERY_CHARS;
        self.mailbox.controller.lock().unwrap().pending = (!self.query_too_long).then(|| Request {
            revision: self.query.revision,
            query: terms(&self.query.text),
            cancelled: self.cancel.clone(),
        });
        self.mailbox.wake.notify_one();
    }

    pub(crate) fn poll(&mut self) -> bool {
        let result = self.mailbox.reply.lock().unwrap().take();
        let Some(result) = result.filter(|result| result.revision == self.query.revision) else {
            return false;
        };
        self.rows = result.rows;
        self.matches = result.matches;
        self.scanned = result.scanned;
        self.unavailable = result.unavailable;
        self.step(0);
        true
    }

    pub(crate) fn loading(&self) -> bool {
        !self.query_too_long && self.scanned < self.paths.len()
    }

    pub(crate) fn step(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(1));
        self.offset = self.offset.clamp(
            self.selected
                .saturating_add(1)
                .saturating_sub(self.page_size),
            self.selected,
        );
    }

    pub(crate) fn status(&self) -> String {
        if self.query_too_long {
            return format!("查询最多支持 {MAX_QUERY_CHARS} 个字符");
        }
        let mut status = format!(
            "{} 项匹配 · 已检查 {}/{}",
            self.matches,
            self.scanned,
            self.paths.len()
        );
        if self.matches > self.rows.len() {
            status.push_str(" · 请细化查询以查看其余结果");
        }
        if self.unavailable > 0 {
            status.push_str(&format!(" · {} 项无法读取", self.unavailable));
        }
        status
    }
}

impl Drop for PhotoSearch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.mailbox.controller.lock().unwrap().closed = true;
        self.mailbox.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(paths: &[PathBuf], cache: &Cache, query: &str) -> SearchResult {
        let request = Request {
            revision: 1,
            query: terms(query),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut answer = SearchResult::default();
        scan(paths, cache, &request, |result| answer = result.clone());
        answer
    }

    #[test]
    fn empty_explicit_field_rejects_entire_scope_without_opening_or_publishing_cancelled() {
        let cache = Cache::new();
        // Deliberately nonexistent names, including Unicode, beyond the
        // display cap. No row may be marked unavailable or opened.
        let paths: Vec<_> = (0..(MAX_ROWS + 31))
            .map(|index| PathBuf::from(format!("unopened-花-{index}.png")))
            .collect();
        for query in [
            "name:",
            "camera:",
            "lens:",
            "date:",
            "gps:",
            "icc:",
            "name:花 camera:",
            "orchid icc:",
            "gps:yes name:",
        ] {
            let answer = run(&paths, &cache, query);
            assert_eq!(answer.scanned, paths.len());
            assert_eq!(
                (answer.matches, answer.unavailable, answer.cache_hits),
                (0, 0, 0)
            );
            assert!(answer.rows.is_empty());
            let cancelled = Request {
                revision: 42,
                query: terms(query),
                cancelled: Arc::new(AtomicBool::new(true)),
            };
            scan(&paths, &cache, &cancelled, |_| {
                panic!("cancelled result published")
            });
        }
        // An empty search (no explicit fields) must still take the old path.
        let empty = run(&[], &cache, "");
        assert_eq!(empty.scanned, 0);
        assert!(terms("name:花").iter().all(|term| !term.value.is_empty()));
        assert!(
            terms("unrecognized:")
                .iter()
                .all(|term| !term.value.is_empty())
        );
    }

    #[test]
    fn filename_projection_preserves_control_replacement_and_unicode_folding() {
        use std::os::unix::ffi::OsStrExt;
        for raw in [
            b"plain-lowercase.png".as_slice(),
            b"IMG_2026.JPG",
            b"control\t\n\x7f.png",
            b"invalid-\xff.png",
            "花-İ-ΟΣ-K-ß.png".as_bytes(),
            "a\u{0085}b\u{009f}.png".as_bytes(),
            b"",
            b"/",
        ] {
            let p = Path::new(std::ffi::OsStr::from_bytes(raw));
            let expected: String = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let actual = ui_name(p);
            assert_eq!(actual, expected);
            assert_eq!(folded_name(&actual), expected.to_lowercase());
        }
        assert!(matches!(ui_name(Path::new("plain.png")), Cow::Borrowed(_)));
        assert!(matches!(folded_name("plain.png"), Cow::Borrowed(_)));
    }

    #[test]
    fn mixed_previous_queries_preserve_order_and_versioned_hits() {
        let dir =
            std::env::temp_dir().join(format!("jwm-photo-search-mixed-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let cache = Cache::new();
        let mut paths = Vec::new();
        let mut versions = Vec::new();
        for index in 0usize..128 {
            let path = dir.join(format!(
                "{}-{index:03}.png",
                if index.is_multiple_of(3) {
                    "take"
                } else {
                    "other"
                }
            ));
            image::RgbImage::new(2, 2).save(&path).unwrap();
            let version = open_image_file(&path).unwrap().1;
            cache.put(
                version,
                &Arc::new(Fields {
                    camera: "fixture orchid".into(),
                    lens: String::new(),
                    date: String::new(),
                    gps: String::new(),
                    icc: String::new(),
                    summary: format!("Fixture {index}"),
                }),
            );
            paths.push(path);
            versions.push(version);
        }
        let subset = run(&paths, &cache, "name:take camera:orchid");
        assert_eq!((subset.matches, subset.cache_hits), (43, 43));
        assert!(
            subset
                .rows
                .iter()
                .map(|row| row.index)
                .eq((0..128).step_by(3))
        );
        let full = run(&paths, &cache, "camera:orchid");
        assert_eq!((full.matches, full.cache_hits), (128, 128));
        assert!(
            full.rows
                .iter()
                .map(|row| row.version)
                .eq(versions.iter().copied())
        );
        assert!(full.rows.iter().map(|row| row.index).eq(0..128));
        let replacement = dir.join("replacement.png");
        image::RgbImage::new(4, 4).save(&replacement).unwrap();
        std::fs::rename(&replacement, &paths[51]).unwrap();
        let later = run(&paths, &cache, "camera:orchid");
        assert_eq!((later.matches, later.cache_hits), (127, 127));
        assert!(
            later
                .rows
                .iter()
                .map(|row| row.index)
                .eq((0..128).filter(|index| *index != 51))
        );
        assert!(!later.rows.iter().any(|row| row.version == versions[51]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn searches_the_scope_and_revalidates_cached_metadata_after_a_replacement() {
        let dir = std::env::temp_dir().join(format!("jwm-photo-search-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("17-花.png");
        image::RgbImage::new(2, 2).save(&path).unwrap();
        let version = open_image_file(&path).unwrap().1;
        let cache = Cache::new();
        cache.put(
            version,
            &Arc::new(Fields::from(PhotoMetadata {
                format: Some("PNG".into()),
                dimensions: Some((2, 2)),
                camera: Some("Fixture ORCHID".into()),
                lens: Some("35 mm".into()),
                captured_at: Some("2024-02-29 08:01:02".into()),
                orientation: None,
                location: Some((-33.5, 149.)),
                color_profile: ColorProfile::Embedded {
                    color_space: "RGB".into(),
                    bytes: 588,
                },
                scan_limited: false,
            })),
        );
        let paths = [path.clone()];
        let query = "name:花 CAMERA:orchid lens:35 date:2024-02 gps:-33.5 icc:rgb";
        let initial = run(&paths, &cache, query);
        assert_eq!(initial.matches, 1);
        assert_eq!(initial.cache_hits, 1);
        assert_eq!(initial.rows[0].version, version);
        assert!(initial.rows[0].summary.contains("Fixture ORCHID"));
        assert_eq!(run(&paths, &cache, "gps:yes icc:yes").matches, 1);
        assert_eq!(run(&paths, &cache, "name:missing gps:yes").matches, 0);

        let replacement = dir.join("replacement.png");
        image::RgbImage::new(4, 4).save(&replacement).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let later = run(&paths, &cache, query);
        assert_eq!(later.matches, 0);
        assert_eq!(later.cache_hits, 0);
        assert!(
            worker::decode_for_view(&path, None, Some(version), &AtomicBool::new(false))
                .is_err_and(|error| error == super::super::CHANGED_IMAGE)
        );

        let entire_scope = vec![path; MAX_ROWS + 17];
        let names = run(&entire_scope, &cache, "name:花");
        assert_eq!(names.matches, entire_scope.len());
        assert_eq!(names.scanned, entire_scope.len());
        assert_eq!(names.rows.len(), MAX_ROWS);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
