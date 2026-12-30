use super::*;
mod cache {include!("cache-extract.rs");}
use cache::IndexedByteCache;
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

#[derive(Clone,Debug,Eq,PartialEq)]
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

#[derive(Clone,Default,Debug,Eq,PartialEq)]
struct SearchResult {
    revision: u64,
    scanned: usize,
    matches: usize,
    unavailable: usize,
    cache_hits: usize,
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

fn scan(
    paths: &[PathBuf],
    cache: &Cache,
    request: &Request,
    mut publish: impl FnMut(&SearchResult),
) {
    let mut result = SearchResult {
        revision: request.revision,
        ..SearchResult::default()
    };
    // An empty explicit field cannot match any name or metadata. The
    // ordinary loop rejects every row before opening a file; publish the
    // same complete empty result directly (e.g. while typing "camera:").
    if request.query.iter().any(|term| term.value.is_empty()) {
        result.scanned = paths.len();
        publish_complete(request, &result, publish);
        return;
    }
    let mut last = Instant::now();
    for (index, path) in paths.iter().enumerate() {
        if request.cancelled.load(Ordering::Relaxed) {
            return;
        }
        result.scanned += 1;
        let title = ui_name(path);
        let name = folded_name(&title);
        let by_name = |term: &Term| {
            matches!(term.field, Field::Any | Field::Name)
                && !term.value.is_empty()
                && name.contains(&term.value)
        };
        let needed = request.query.iter().filter(|term| !by_name(term));
        if !needed
            .clone()
            .any(|term| term.field == Field::Name || term.value.is_empty())
        {
            match examine(
                path,
                &request.cancelled,
                cache,
                needed,
                &mut result.cache_hits,
            ) {
                Ok(Some((version, summary))) => {
                    result.matches += 1;
                    if result.rows.len() < MAX_ROWS {
                        result.rows.push(PhotoHit {
                            index,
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
        if last.elapsed() >= UPDATE && !request.cancelled.load(Ordering::Relaxed) {
            publish(&result);
            last = Instant::now();
        }
    }
    publish_complete(request, &result, publish);
}

fn publish_complete(
    request: &Request,
    result: &SearchResult,
    mut publish: impl FnMut(&SearchResult),
) {
    if !request.cancelled.load(Ordering::Relaxed) {
        if std::env::var_os("JWM_PHOTO_SEARCH_TRACE").is_some_and(|value| value == "1") {
            eprintln!(
                "JWM_PHOTO_SEARCH revision={} scanned={} matches={} cache_hits={} unavailable={}",
                result.revision,
                result.scanned,
                result.matches,
                result.cache_hits,
                result.unavailable
            );
        }
        publish(result);
    }
}

fn examine<'a>(
    path: &Path,
    cancelled: &AtomicBool,
    cache: &Cache,
    mut needed: impl Iterator<Item = &'a Term>,
    cache_hits: &mut usize,
) -> Result<Option<(FileVersion, String)>, String> {
    let (source, version) = open_image_file(path)?;
    let Some(first) = needed.next() else {
        return Ok(Some((version, String::new())));
    };
    let fields = match cache.get(version) {
        Some(fields) => {
            verify_image_source(&source, path, version)?;
            *cache_hits += 1;
            fields
        }
        None => {
            let fields = Arc::new(Fields::from(worker::metadata_from_source(
                &source, version, cancelled,
            )?));
            verify_image_source(&source, path, version)?;
            cache.put(version, &fields);
            fields
        }
    };
    Ok(
        (fields.matches(first) && needed.all(|term| fields.matches(term)))
            .then(|| (version, fields.summary.clone())),
    )
}

pub(super) fn run(paths:&[PathBuf],query:&str,cache:&Arc<Cache>)->(u64,String){let request=Request{revision:1,query:terms(query),cancelled:Arc::new(AtomicBool::new(false))};let mut out=SearchResult::default();let start=Instant::now();scan(paths,cache,&request,|r|out=r.clone());let ns=start.elapsed().as_nanos() as u64;(ns,format!("{out:?}"))}
 pub(super) fn seed(paths:&[PathBuf])->Arc<Cache>{let cache=Cache::new();for (i,p) in paths.iter().enumerate(){let (_,v)=open_image_file(p).unwrap();cache.put(v,&Arc::new(Fields{camera:if i%7==0{"orchid".into()}else{"rose".into()},lens:"35 mm".into(),date:"2024".into(),gps:"".into(),icc:"rgb".into(),summary:format!("Fixture {i:04} · 35 mm · 2024")}));}cache}

#[cfg(test)] fn run_test(paths:&[PathBuf],cache:&Cache,query:&str)->SearchResult{
 let request=Request{revision:1,query:terms(query),cancelled:Arc::new(AtomicBool::new(false))};
 let mut answer=SearchResult::default();scan(paths,cache,&request,|result|answer=result.clone());answer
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
            let answer = run_test(&paths, &cache, query);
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
        let empty = run_test(&[], &cache, "");
        assert_eq!(empty.scanned, 0);
        assert!(terms("name:花").iter().all(|term| !term.value.is_empty()));
        assert!(
            terms("unrecognized:")
                .iter()
                .all(|term| !term.value.is_empty())
        );
    }


pub(super) fn exercise(paths:&[PathBuf],query:&str,repeat:usize,cancel:bool)->(u128,(usize,usize,usize,usize,usize)){
 let cache=Cache::new();let request=Request{revision:1,query:terms(query),cancelled:Arc::new(AtomicBool::new(cancel))};let mut got=(0,0,0,0,0);
 let t=Instant::now();for _ in 0..repeat {scan(paths,&cache,&request,|r|{got=(r.scanned,r.matches,r.unavailable,r.cache_hits,r.rows.len()); std::hint::black_box(&got);});}
 (t.elapsed().as_nanos(),got)
}
