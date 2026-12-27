//! Backend-independent bitmap text rasterization.
//!
//! Both compositor backends (X11/GLX and Wayland-udev/GLES) need to draw debug
//! HUD/overlay text, and historically each carried its own byte-identical copy of
//! this CPU rasterizer. The pixel output has no GL dependency, so it lives here
//! once; each backend uploads the returned RGBA buffer to a texture in its own
//! API-specific way.

mod clusters;
mod color;
use ab_glyph::{Font, FontArc, GlyphId, ScaleFont, point};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

const FONT_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
// A title can contain hundreds of unrelated missing glyphs. Resolve those
// best-effort, within one shared budget across all fitting measurements.
const MAX_FALLBACK_QUERIES_PER_TEXT: usize = 8;
const FALLBACK_QUERY_BUDGET: Duration = Duration::from_millis(250);

struct FontLookupBudget {
    remaining: usize,
    deadline: Instant,
}

impl FontLookupBudget {
    fn new() -> Self {
        Self {
            remaining: MAX_FALLBACK_QUERIES_PER_TEXT,
            deadline: Instant::now() + FALLBACK_QUERY_BUDGET,
        }
    }

    fn next_timeout(&mut self) -> Option<Duration> {
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        if self.remaining == 0 || timeout.is_zero() {
            return None;
        }
        self.remaining -= 1;
        Some(timeout.min(FONT_QUERY_TIMEOUT))
    }
}

const MAX_FONT_QUERY_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_FONT_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_FONT_DESCRIPTION_BYTES: usize = 1024;
const MAX_UI_FONT_CACHE_ENTRIES: usize = 4;
const MAX_FALLBACK_FONT_CACHE_ENTRIES: usize = 8;
const MAX_FALLBACK_MISS_CACHE_ENTRIES: usize = 4096;
const MAX_TEXT_INPUT_BYTES: usize = 64 * 1024;
const MAX_TEXT_TEXTURE_DIMENSION: u32 = 16_384;
const MAX_TEXT_TEXTURE_BYTES: usize = 64 * 1024 * 1024;

static UI_FONTS: LazyLock<Mutex<HashMap<String, Option<FontArc>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Fonts pulled in to cover glyphs the configured UI font lacks — CJK, emoji,
/// anything outside a typical programming face. Kept in discovery order and
/// scanned in memory, so covering a whole script costs one `fc-match` rather
/// than one per character.
static FALLBACK_FONTS: LazyLock<Mutex<Vec<FontArc>>> = LazyLock::new(|| Mutex::new(Vec::new()));

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FallbackRequest {
    Character(char),
    ColorBitmap,
}

/// A missing color face or codepoint must not spawn `fc-match` on every repaint.
static FALLBACK_MISSES: LazyLock<Mutex<HashSet<FallbackRequest>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

const MAX_FONT_CANDIDATES: usize = 12;
const MAX_UNSUPPORTED_FONT_FILES: usize = 64;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FontFileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
fn font_file_stamp(path: &Path) -> Result<FontFileStamp, ()> {
    let metadata = std::fs::metadata(path).map_err(|_| ())?;
    if !metadata.is_file() {
        return Err(());
    }
    Ok(FontFileStamp {
        dev: metadata.dev(),
        ino: metadata.ino(),
        len: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}
static UNSUPPORTED_FONT_FILES: LazyLock<Mutex<HashMap<PathBuf, FontFileStamp>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn remember_unsupported_font(
    cache: &mut HashMap<PathBuf, FontFileStamp>,
    path: &Path,
    stamp: FontFileStamp,
) {
    if !cache.contains_key(path) && cache.len() >= MAX_UNSUPPORTED_FONT_FILES {
        cache.clear();
    }
    cache.insert(path.to_owned(), stamp);
}

fn known_unsupported_font_format(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x80,0x01]) // Type1 PFB; never an OpenType header.
        || bytes.starts_with(b"%!PS-AdobeFont")
        || bytes.starts_with(b"%!FontType1")
        || bytes.starts_with(b"wOFF")
        || bytes.starts_with(b"wOF2")
}

/// Only identified unsupported formats are deterministic negative facts.
/// InvalidFont can also mean a supported font is only partially written, so
/// unknown/supported headers remain retryable rather than poisoning glyph misses.
/// InvalidFont describes these exact bytes, not a temporary I/O failure.
/// Cache only a stable file revision; a later candidate lookup retries changed
/// stamps. The existing per-codepoint miss cache still requires a component
/// restart after font installation. No font bytes are retained here.
fn load_font_candidate(
    path: &Path,
    required: Option<char>,
    remaining: &mut usize,
    deadline: Instant,
    cache: &Mutex<HashMap<PathBuf, FontFileStamp>>,
) -> Result<Option<FontArc>, ()> {
    let stamp = font_file_stamp(path)?;
    if cache
        .lock()
        .is_ok_and(|cache| cache.get(path) == Some(&stamp))
    {
        return Ok(None);
    }
    if Instant::now() >= deadline || *remaining == 0 {
        return Err(());
    }
    let bytes = read_regular_file_bounded(path, (*remaining).min(MAX_FONT_FILE_BYTES)).ok_or(())?;
    *remaining = remaining.saturating_sub(bytes.len());
    if font_file_stamp(path)? != stamp {
        return Err(());
    }
    let unsupported_format = known_unsupported_font_format(&bytes);
    let font = match FontArc::try_from_vec(bytes) {
        Ok(font) => font,
        Err(_) => {
            if !unsupported_format {
                return Err(());
            }
            if font_file_stamp(path)? != stamp {
                return Err(());
            }
            if let Ok(mut cache) = cache.lock() {
                remember_unsupported_font(&mut cache, path, stamp);
            }
            return Ok(None);
        }
    };
    Ok(required
        .is_none_or(|ch| font.glyph_id(ch).0 != 0)
        .then_some(font))
}

fn query_font_candidates(pattern: &str, timeout: Duration) -> Result<Vec<String>, ()> {
    let output = crate::external_command::output_with_limits(
        "fc-match",
        &["-s", "-f", "%{file}\n", "--", pattern],
        timeout,
        MAX_FONT_QUERY_OUTPUT_BYTES,
    )
    .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    parse_font_candidates(&output.stdout)
}

fn parse_font_candidates(output: &[u8]) -> Result<Vec<String>, ()> {
    if output.len() > MAX_FONT_QUERY_OUTPUT_BYTES {
        return Err(());
    }
    let text = std::str::from_utf8(output).map_err(|_| ())?;
    let mut paths = Vec::new();
    for path in text.lines().map(str::trim).filter(|path| !path.is_empty()) {
        if !Path::new(path).is_absolute() || paths.iter().any(|known| known == path) {
            continue;
        }
        paths.push(path.to_owned());
        if paths.len() == MAX_FONT_CANDIDATES {
            break;
        }
    }
    Ok(paths)
}

fn first_usable_candidate<T>(
    paths: &[String],
    mut load: impl FnMut(&Path) -> Result<Option<T>, ()>,
) -> Result<Option<T>, ()> {
    let mut unavailable = false;
    for path in paths.iter().take(MAX_FONT_CANDIDATES) {
        match load(Path::new(path)) {
            Ok(Some(font)) => return Ok(Some(font)),
            Ok(None) => {}
            Err(()) => unavailable = true,
        }
    }
    // A temporarily unreadable candidate is not evidence that
    // the system has no glyph; do not poison the persistent miss cache.
    if unavailable { Err(()) } else { Ok(None) }
}

fn load_font_candidates(
    pattern: &str,
    required: Option<char>,
    timeout: Duration,
) -> Result<Option<FontArc>, ()> {
    let deadline = Instant::now() + timeout;
    let paths = query_font_candidates(pattern, timeout)?;
    let mut remaining = MAX_FONT_FILE_BYTES;
    first_usable_candidate(&paths, |path| {
        load_font_candidate(
            path,
            required,
            &mut remaining,
            deadline,
            &UNSUPPORTED_FONT_FILES,
        )
    })
}

fn read_regular_file_bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        // A malicious or raced fontconfig path must not block on a FIFO.
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > u64::try_from(limit).ok()? {
        return None;
    }

    let sentinel_limit = u64::try_from(limit).ok()?.checked_add(1)?;
    let capacity = usize::try_from(metadata.len()).ok()?.min(limit);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(sentinel_limit).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

fn cache_ui_font_entry(
    cache: &mut HashMap<String, Option<FontArc>>,
    family: String,
    font: Option<FontArc>,
) {
    if cache.len() >= MAX_UI_FONT_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(family, font);
}

fn remember_fallback_miss_in(cache: &mut HashSet<FallbackRequest>, request: FallbackRequest) {
    if cache.len() >= MAX_FALLBACK_MISS_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(request);
}

fn remember_fallback_miss(request: FallbackRequest) {
    if let Ok(mut misses) = FALLBACK_MISSES.lock() {
        remember_fallback_miss_in(&mut misses, request);
    }
}

pub(crate) fn rgba_texture_len(width: u32, height: u32) -> Option<usize> {
    if width > MAX_TEXT_TEXTURE_DIMENSION || height > MAX_TEXT_TEXTURE_DIMENSION {
        return None;
    }
    let bytes = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    (bytes <= MAX_TEXT_TEXTURE_BYTES).then_some(bytes)
}

/// The fontconfig pattern that asks for any font covering `ch`.
///
/// Split out because it is the one piece of the fallback path that can be
/// tested without knowing which fonts happen to be installed.
fn charset_pattern(ch: char) -> String {
    format!(":charset={:x}", ch as u32)
}

/// Which font draws a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlyphSource {
    /// The configured UI font covers it.
    Primary,
    /// Index into [`FALLBACK_FONTS`].
    Fallback(usize),
    /// Nothing installed covers it.
    Missing,
}

/// Decide which font draws `ch`, pulling in a fallback the first time a
/// script turns up.
fn glyph_for_char(
    primary: &FontArc,
    ch: char,
    budget: &mut FontLookupBudget,
) -> (GlyphSource, GlyphId) {
    // Keep the glyph ID found during coverage checks. Looking it up again
    // is particularly costly when a label alternates between scripts.
    let id = primary.glyph_id(ch);
    if id.0 != 0 {
        (GlyphSource::Primary, id)
    } else if let Some((index, id)) = fallback_glyph(ch, budget) {
        (GlyphSource::Fallback(index), id)
    } else {
        (GlyphSource::Missing, primary.glyph_id('?'))
    }
}

fn fallback_glyph(ch: char, budget: &mut FontLookupBudget) -> Option<(usize, GlyphId)> {
    fallback_match(FallbackRequest::Character(ch), budget, |font| {
        let id = font.glyph_id(ch);
        (id.0 != 0).then_some(id)
    })
}

/// Color presentation and single-codepoint lookup share the same budgets,
/// stable font indices and miss cache. Probe only metadata under the lock.
fn fallback_match<T>(
    request: FallbackRequest,
    budget: &mut FontLookupBudget,
    probe: impl Fn(&FontArc) -> Option<T>,
) -> Option<(usize, T)> {
    let cached = |fonts: &[FontArc]| {
        fonts
            .iter()
            .enumerate()
            .find_map(|(index, font)| probe(font).map(|value| (index, value)))
    };
    let fallback_cache_full = {
        let fonts = FALLBACK_FONTS.lock().ok()?;
        if let Some(found) = cached(&fonts) {
            return Some(found);
        }
        fonts.len() >= MAX_FALLBACK_FONT_CACHE_ENTRIES
    };
    if FALLBACK_MISSES
        .lock()
        .is_ok_and(|misses| misses.contains(&request))
    {
        return None;
    }
    // Entries cannot be evicted: a GlyphSource index may be in use by a
    // concurrent resolve. Once the small cache is full, remember the miss and
    // render the primary font's question mark instead of retaining more font
    // files or repeatedly invoking fontconfig.
    if fallback_cache_full {
        remember_fallback_miss(request);
        return None;
    }
    // Budget exhaustion is not evidence that no installed font covers this
    // character. Do not poison the persistent miss cache for later labels.
    let timeout = budget.next_timeout()?;
    let result = match request {
        FallbackRequest::Character(ch) => {
            load_font_candidates(&charset_pattern(ch), Some(ch), timeout)
        }
        FallbackRequest::ColorBitmap => load_font_candidates(":color=true", None, timeout),
    };
    // A helper timeout or transient file error is not a persistent miss.
    let font = result.ok()?;
    let Some(value) = font.as_ref().and_then(&probe) else {
        remember_fallback_miss(request);
        return None;
    };
    let font = font?;
    let mut fonts = FALLBACK_FONTS.lock().ok()?;
    // Another renderer may have resolved the same script while fontconfig was
    // running. Reuse its entry and re-check the hard limit under the lock.
    if let Some(found) = cached(&fonts) {
        return Some(found);
    }
    if fonts.len() >= MAX_FALLBACK_FONT_CACHE_ENTRIES {
        drop(fonts);
        remember_fallback_miss(request);
        return None;
    }
    fonts.push(font);
    Some((fonts.len() - 1, value))
}

/// Resolve the compositor-owned decorations of one panel with one fallback
/// budget, not a new 250 ms search window per icon.
pub(crate) fn ui_glyph_coverage(font_description: &str) -> impl FnMut(char) -> bool {
    let font = load_ui_font(font_description);
    let mut budget = FontLookupBudget::new();
    move |ch| {
        font.as_ref()
            .is_some_and(|font| glyph_for_char(font, ch, &mut budget).0 != GlyphSource::Missing)
    }
}

/// Stable coverage of the configured font itself for decorations that also
/// affect input geometry. Do not depend on fallback timing or budget here.
pub(crate) fn configured_ui_font_covers(font_description: &str, ch: char) -> bool {
    load_ui_font(font_description).is_some_and(|font| font.glyph_id(ch).0 != 0)
}

/// The font behind a source, cloned out of the cache.
fn font_for_source(primary: &FontArc, source: GlyphSource) -> Option<FontArc> {
    match source {
        GlyphSource::Primary | GlyphSource::Missing => Some(primary.clone()),
        GlyphSource::Fallback(index) => FALLBACK_FONTS.lock().ok()?.get(index).cloned(),
    }
}

/// One line resolved to (font index, glyph) pairs, plus the fonts used.
///
/// Resolving up front means the width pass and the draw pass agree on which
/// font drew what, which is what keeps advances and kerning consistent.
#[derive(Default)]
struct ResolvedLine {
    glyphs: Vec<(usize, GlyphId)>,
}

impl ResolvedLine {
    fn resolve<'a>(
        &mut self,
        fonts: &mut Vec<FontArc>,
        sources: &mut Vec<GlyphSource>,
        primary: &FontArc,
        line: &'a str,
        budget: &mut FontLookupBudget,
        shapes: &mut clusters::Shapes<'a>,
    ) {
        self.glyphs.clear();
        if line.len() > self.glyphs.capacity() {
            self.glyphs.reserve(line.chars().count());
        }
        let mut append = |(source, id)| {
            // Sources are compared, not font handles: `FontArc` has no pointer
            // identity to compare, and the source *is* the identity.
            let index = if let Some(index) = sources.iter().position(|known| *known == source) {
                index
            } else {
                let Some(font) = font_for_source(primary, source) else {
                    return;
                };
                fonts.push(font);
                sources.push(source);
                fonts.len() - 1
            };
            self.glyphs.push((index, id));
        };
        if line.is_ascii() {
            for ch in line.chars() {
                append(glyph_for_char(primary, ch, budget));
            }
        } else {
            for cluster in line.graphemes(true) {
                shapes.glyphs(cluster, primary, budget, &mut append);
            }
        }
    }
}

/// Extract the conventional trailing point size from a fontconfig pattern.
/// `SauceCodePro Nerd Font Regular 11` becomes 11pt (about 18 physical px for
/// the system UI); patterns without a size use the modern 18px default.
pub(crate) fn ui_font_pixel_size(description: &str) -> f32 {
    description
        .split_whitespace()
        .next_back()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|pt| pt.is_finite())
        .map(|pt| (pt * 1.6).clamp(14.0, 32.0))
        .unwrap_or(18.0)
}

// Layout and fitting look up the same cached font for every label. Most
// configured names are already normalized and can be borrowed on a hit.
fn ui_font_family(description: &str) -> Cow<'_, str> {
    let mut family = description.trim();
    let styles = [
        "regular", "book", "medium", "semibold", "bold", "italic", "oblique",
    ];
    for (i, part) in family.split_whitespace().rev().enumerate() {
        let size = i == 0 && part.parse::<f32>().is_ok();
        if !size && !styles.iter().any(|style| part.eq_ignore_ascii_case(style)) {
            break;
        }
        family = family[..family.len() - part.len()].trim_end();
    }
    if family.is_empty() {
        "monospace".into()
    } else if family.contains("  ") || family.chars().any(|ch| ch != ' ' && ch.is_whitespace()) {
        let mut normalized = String::with_capacity(family.len());
        for word in family.split_whitespace() {
            if !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push_str(word);
        }
        normalized.into()
    } else {
        family.into()
    }
}

fn load_ui_font(description: &str) -> Option<FontArc> {
    if description.len() > MAX_FONT_DESCRIPTION_BYTES {
        return None;
    }
    let family = ui_font_family(description);
    if let Some(cached) = UI_FONTS.lock().ok()?.get(family.as_ref()).cloned() {
        return cached;
    }
    let font = load_font_candidates(&family, None, FONT_QUERY_TIMEOUT)
        .ok()
        .flatten();
    if let Ok(mut fonts) = UI_FONTS.lock() {
        if let Some(cached) = fonts.get(family.as_ref()).cloned() {
            return cached;
        }
        cache_ui_font_entry(&mut fonts, family.into_owned(), font.clone());
    }
    font
}

#[cfg(test)]
pub(crate) fn ui_glyphs_available_for_test(description: &str, text: &str) -> bool {
    let Some(primary) = load_ui_font(description) else {
        return false;
    };
    let mut budget = FontLookupBudget::new();
    text.chars()
        .all(|ch| glyph_for_char(&primary, ch, &mut budget).0 != GlyphSource::Missing)
}

/// Transparent margin the rasterizer leaves on every side, so an overhanging
/// glyph edge is not clipped by the texture bounds.
const TEXT_PAD: u32 = 2;

#[derive(Default)]
struct Pen {
    x: f32,
    previous: Option<(usize, GlyphId)>,
}

impl Pen {
    fn advance(&mut self, fonts: &[FontArc], line: &ResolvedLine, pixel_size: f32) {
        for &(font_index, id) in &line.glyphs {
            let scaled = fonts[font_index].as_scaled(pixel_size);
            // Kerning is local to one font, including across adjacent clusters.
            if let Some((prev_index, prev_id)) = self.previous
                && prev_index == font_index
            {
                self.x += scaled.kern(prev_id, id);
            }
            self.x += scaled.h_advance(id);
            self.previous = Some((font_index, id));
        }
    }
}

/// Advance width of one resolved line, kerning included.
fn resolved_line_width(fonts: &[FontArc], line: &ResolvedLine, pixel_size: f32) -> f32 {
    let mut pen = Pen::default();
    pen.advance(fonts, line, pixel_size);
    pen.x
}

/// Byte offset and logical x of every insertion point. Resolve each
/// grapheme once with the same kerning, font budget and fallback as drawing.
/// The first stop includes the rasterizer's left margin.
pub(crate) fn ui_caret_stops(
    text: &str,
    description: &str,
    size: f32,
    scale: f32,
) -> Vec<(usize, f32)> {
    if text.len() > MAX_TEXT_INPUT_BYTES {
        return Vec::new();
    }
    let Some(font) = load_ui_font(description) else {
        let width = GLYPH_W as f32 * (2.0 * scale).round() / scale;
        let mut stops = vec![(0, 0.)];
        let mut x = 0.;
        for (i, cluster) in text.grapheme_indices(true) {
            x += width * cluster.chars().count() as f32;
            stops.push((i + cluster.len(), x));
        }
        return stops;
    };
    let mut stops = vec![(0, TEXT_PAD as f32)];
    let mut fonts = Vec::new();
    let mut sources = Vec::new();
    let mut line = ResolvedLine::default();
    let mut budget = FontLookupBudget::new();
    let mut shapes = clusters::Shapes::default();
    let mut pen = Pen::default();
    for (i, cluster) in text.grapheme_indices(true) {
        line.resolve(
            &mut fonts,
            &mut sources,
            &font,
            cluster,
            &mut budget,
            &mut shapes,
        );
        pen.advance(&fonts, &line, size);
        stops.push((i + cluster.len(), TEXT_PAD as f32 + pen.x));
    }
    stops
}

/// Width in pixels [`render_ui_text_to_rgba`] would return for `text`, without
/// rasterizing it. Single line: callers that fit text to a box measure one
/// candidate after another, and outlining every glyph of each would cost far
/// more than the search.
pub(crate) fn measure_ui_text_width(text: &str, font_description: &str, pixel_size: f32) -> u32 {
    if text.is_empty() {
        return 0;
    }
    width_measurer(font_description, pixel_size, &mut FontLookupBudget::new())(text)
}

/// A fitting search measures several candidates in the same font. Keep the
/// font handles and glyph storage local to that search, including its budget.
/// No text or fallback decision is cached across labels.
fn width_measurer(
    font_description: &str,
    pixel_size: f32,
    budget: &mut FontLookupBudget,
) -> impl FnMut(&str) -> u32 {
    let font = load_ui_font(font_description);
    let mut fonts = Vec::new();
    let mut sources = Vec::new();
    let mut line = ResolvedLine::default();
    move |text| {
        let Some(font) = &font else {
            // Matches the bitmap fallback the rasterizer drops to.
            return text.chars().count() as u32 * GLYPH_W * 2;
        };
        line.resolve(
            &mut fonts,
            &mut sources,
            font,
            text,
            budget,
            &mut clusters::Shapes::default(),
        );
        (resolved_line_width(&fonts, &line, pixel_size).ceil() as u32).saturating_add(TEXT_PAD * 2)
    }
}

/// The longest prefix of `text` that fits `max_width` pixels, with an ellipsis
/// standing in for what was cut.
///
/// Truncating by character count would cut a proportional face in the wrong
/// place — `WWWWW` and `iiiii` are not the same width — so the cut is found by
/// measuring on grapheme boundaries so a joined character is never split.
/// Returns an empty string when not even the ellipsis fits.
///
/// The result is always one line: a window title carrying a newline would
/// otherwise be measured as one line and rasterized as two, and the second one
/// would hang below whatever box the caller sized from the measurement.
pub(crate) fn fit_ui_text(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
) -> String {
    let collapsed: String = {
        let mut out = String::with_capacity(text.len());
        let mut in_space = false;
        for ch in text.chars() {
            if ch.is_whitespace() || ch.is_control() {
                in_space = true;
                continue;
            }
            if in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = false;
            out.push(ch);
        }
        out
    };
    fit_ui_line(
        collapsed.as_str(),
        font_description,
        pixel_size,
        max_width,
        false,
        &mut FontLookupBudget::new(),
    )
}

/// Fit a one-line input field while retaining the text nearest its caret.
///
/// A normal label keeps its beginning, but doing that to a query makes the
/// characters currently being typed disappear as soon as the field fills.
/// This variant puts the ellipsis at the leading edge and keeps the suffix.
pub(crate) fn fit_ui_text_tail(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
) -> String {
    let collapsed: String = {
        let mut out = String::with_capacity(text.len());
        let mut in_space = false;
        for ch in text.chars() {
            if ch.is_whitespace() || ch.is_control() {
                in_space = true;
                continue;
            }
            if in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = false;
            out.push(ch);
        }
        out
    };
    fit_ui_line(
        collapsed.as_str(),
        font_description,
        pixel_size,
        max_width,
        true,
        &mut FontLookupBudget::new(),
    )
}

/// Fit every line of a preformatted UI block independently while preserving
/// its line count and leading alignment.
///
/// Panel lists are rasterized as one texture and their row highlight is
/// derived from that texture's height. Wrapping or dropping an empty line
/// would therefore make the visual row disagree with the action Enter invokes.
pub(crate) fn fit_ui_text_lines(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
) -> String {
    let mut budget = FontLookupBudget::new();
    let mut fitted = String::with_capacity(text.len().min(max_width as usize));
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            fitted.push('\n');
        }
        // Newlines were split above. Other controls are never useful in a
        // panel row, but replacing them with a space retains column alignment.
        let cleaned: String = line
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let cleaned = cleaned.trim_end();
        fitted.push_str(&fit_ui_line(
            cleaned,
            font_description,
            pixel_size,
            max_width,
            false,
            &mut budget,
        ));
    }
    fitted
}

/// Wrap protected confirmation values in one glyph pass. Share one bounded
/// fallback lookup budget across the complete value; measuring every candidate
/// prefix separately can otherwise block the WM on large configuration values.
pub(crate) fn wrap_ui_text_lines(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
) -> Vec<String> {
    wrap_paragraph(text, font_description, pixel_size, max_width, false)
}

/// Prefer natural breaks for prose, falling back to a glyph boundary for
/// long URLs, code and scripts without spaces. Protected values retain
/// their exact original line-breaking policy.
pub(crate) fn wrap_paragraph(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
    prefer_words: bool,
) -> Vec<String> {
    let Some(primary) = load_ui_font(font_description) else {
        let columns = (max_width / (GLYPH_W * 2)).clamp(1, 256) as usize;
        let mut lines = Vec::new();
        let mut line = String::new();
        let mut count = 0;
        clusters::for_wrapping(text, |unit, chars| {
            if count > 0 && count + chars > columns {
                lines.push(std::mem::take(&mut line));
                count = 0;
            }
            line.push_str(unit);
            count += chars;
        });
        if !line.is_empty() {
            lines.push(line);
        }
        return lines;
    };
    let mut budget = FontLookupBudget::new();
    let mut fonts: Vec<FontArc> = Vec::new();
    let mut sources = Vec::new();
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut word_start = None;
    let mut count = 0;
    let mut width = (TEXT_PAD * 2) as f32;
    let mut previous: Option<(usize, GlyphId)> = None;
    let mut shapes = clusters::Shapes::default();
    clusters::for_wrapping(text, |unit, chars| {
        let mut last = None;
        let mut advance = 0.0;
        let mut kern = 0.0;
        shapes.glyphs(unit, &primary, &mut budget, |(source, id)| {
            let index = if let Some(index) = sources.iter().position(|known| *known == source) {
                index
            } else {
                let font = font_for_source(&primary, source).unwrap_or_else(|| primary.clone());
                fonts.push(font);
                sources.push(source);
                fonts.len() - 1
            };
            let scaled = fonts[index].as_scaled(pixel_size);
            // Unknown glyphs may resolve on a later frame. Reserve two ems
            // so font fallback cannot omit a protected value's tail.
            advance += if source == GlyphSource::Missing {
                scaled.h_advance(id).max(pixel_size * 2.0)
            } else {
                scaled.h_advance(id)
            };
            if let Some((old, prev)) = last.or(previous)
                && old == index
            {
                // Only kerning at the start of the cluster depends on
                // whether the complete unit wraps to the next line.
                if last.is_none() {
                    kern = scaled.kern(prev, id);
                } else {
                    advance += scaled.kern(prev, id);
                }
            }
            last = Some((index, id));
        });
        let whitespace = unit.starts_with(char::is_whitespace);
        if !line.is_empty() && (count + chars > 256 || width + advance + kern > max_width as f32) {
            // Move a word only if it still fits together on the next line.
            // A long CJK run or URL may already require a cluster break.
            if let Some((at, before, chars)) =
                word_start.take().filter(|&(_, before, old_count)| {
                    !whitespace
                        && !line.ends_with(char::is_whitespace)
                        && count - old_count + chars <= 256
                        && width - before + advance + kern <= max_width as f32
                })
            {
                let tail = line.split_off(at);
                lines.push(std::mem::replace(&mut line, tail));
                width -= before;
                count -= chars;
            } else {
                lines.push(std::mem::take(&mut line));
                count = 0;
                width = (TEXT_PAD * 2) as f32;
                previous = None;
                kern = 0.0;
            }
        }
        if prefer_words
            && !whitespace
            && line.ends_with(char::is_whitespace)
            && !line.trim().is_empty()
        {
            word_start = Some((line.len(), width - (TEXT_PAD * 2) as f32 + kern, count));
        }
        line.push_str(unit);
        count += chars;
        width += advance + kern;
        previous = last.or(previous);
    });
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Bound the search from the visible edge. A long title's hidden suffix
/// must not consume the lookup budget shared by subsequent rows. Queries
/// keep their suffix instead, so probe from the caret in that case.
fn overflowing_span(
    text: &str,
    keep_tail: bool,
    pixel_size: f32,
    max_width: u32,
    mut fits: impl FnMut(&str) -> bool,
) -> Option<&str> {
    // A wide title can fit hundreds of narrow glyphs. Size the initial
    // probe for quarter-em glyphs so it usually fits in a single pass.
    // Only measured advances decide the cut. Keep query probes small to
    // prioritize missing glyphs near the caret.
    let mut count = if keep_tail {
        64
    } else {
        ((max_width as f32 / (pixel_size * 0.25)) as usize).max(64)
    };
    loop {
        let probe = if text.len() <= count {
            text
        } else if text.len() <= count.saturating_mul(4) && text.is_ascii() {
            if keep_tail {
                &text[text.len() - count..]
            } else {
                &text[..count]
            }
        } else if keep_tail {
            let start = text
                .grapheme_indices(true)
                .rev()
                .nth(count - 1)
                .map_or(0, |(i, _)| i);
            &text[start..]
        } else {
            let end = text
                .grapheme_indices(true)
                .nth(count)
                .map_or(text.len(), |(i, _)| i);
            &text[..end]
        };
        if !fits(probe) {
            return Some(probe);
        }
        if probe.len() == text.len() {
            return None;
        }
        count *= 2;
    }
}

/// Pixel-fit an already normalized line. `keep_tail` selects which side sits
/// next to the ellipsis.
fn fit_ui_line(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    max_width: u32,
    keep_tail: bool,
    budget: &mut FontLookupBudget,
) -> String {
    const ELLIPSIS: char = '…';

    if text.is_empty() || max_width == 0 {
        return String::new();
    }
    // Exposé compares fitted labels to an unbounded, normalized title.
    // A u32 width always fits this budget, even after saturating the padding.
    if max_width == u32::MAX {
        return text.to_owned();
    }
    let mut measure = width_measurer(font_description, pixel_size, budget);
    let mut fits = |s: &str| measure(s) <= max_width;
    let Some(text) = overflowing_span(text, keep_tail, pixel_size, max_width, &mut fits) else {
        return text.to_owned();
    };

    let starts: Vec<usize> = if text.is_ascii() {
        (0..=text.len()).collect()
    } else {
        text.grapheme_indices(true)
            .map(|(index, _)| index)
            .chain(std::iter::once(text.len()))
            .collect()
    };
    let characters = starts.len() - 1;

    // Binary search the longest side that still fits once the ellipsis is on
    // it. `fits` is monotone in the number of retained characters, so this
    // converges in a handful of measurements.
    let mut low = 0usize;
    let mut high = characters;
    let mut candidate = ELLIPSIS.to_string();
    if !fits(&candidate) {
        return String::new();
    }
    let write_candidate = |candidate: &mut String, retained: usize| {
        candidate.clear();
        if keep_tail {
            candidate.push(ELLIPSIS);
            candidate.push_str(&text[starts[characters - retained]..]);
        } else {
            candidate.push_str(text[..starts[retained]].trim_end());
            candidate.push(ELLIPSIS);
        }
    };
    while low < high {
        let middle = (low + high).div_ceil(2);
        write_candidate(&mut candidate, middle);
        if fits(&candidate) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    write_candidate(&mut candidate, low);
    candidate
}

/// Render UTF-8 UI text with the configured TrueType/OpenType font. This path
/// supports Nerd Font private-use glyphs and produces smooth alpha coverage.
/// The embedded bitmap font remains the dependency-free fallback.
pub fn render_ui_text_to_rgba(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    fg: [u8; 4],
) -> (Vec<u8>, u32, u32) {
    render_ui_text_to_rgba_at_scale(text, font_description, pixel_size, 1.0, fg)
}

/// Rasterize at output resolution without changing logical advances, padding
/// or line heights. This keeps Shell Hub text and control/hit spans aligned.
pub(crate) fn render_ui_text_to_rgba_at_scale(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    output_scale: f32,
    fg: [u8; 4],
) -> (Vec<u8>, u32, u32) {
    render_ui_rows(text, font_description, pixel_size, output_scale, fg, 0.0)
}

/// The same minimum pitch used when rasterizing. Secondary text needs this
/// value even when the available row space is less than a natural line.
pub(crate) fn ui_line_height(description: &str, px: f32) -> f32 {
    load_ui_font(description).map_or(0., |font| natural_height(&font, px))
}

fn natural_height(font: &FontArc, pixel_size: f32) -> f32 {
    let scaled = font.as_scaled(pixel_size);
    (scaled.ascent() - scaled.descent() + scaled.line_gap())
        .ceil()
        .max(1.0)
}

/// Increase the line box without scaling glyphs or changing horizontal
/// metrics. The compositor recovers this same pitch from the bitmap for
/// pointer targets, icons, sliders and fractional scrolling.
pub(crate) fn render_ui_rows(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    output_scale: f32,
    fg: [u8; 4],
    min_pitch: f32,
) -> (Vec<u8>, u32, u32) {
    render_aligned_rows(
        text,
        font_description,
        pixel_size,
        output_scale,
        fg,
        min_pitch,
        false,
    )
}

/// Align the secondary column without inserting spaces into proportional text.
pub(crate) fn render_aligned_rows(
    text: &str,
    font_description: &str,
    pixel_size: f32,
    output_scale: f32,
    fg: [u8; 4],
    min_pitch: f32,
    align_end: bool,
) -> (Vec<u8>, u32, u32) {
    if !output_scale.is_finite() || !(1.0..=4.0).contains(&output_scale) {
        return (Vec::new(), 0, 0);
    }
    if text.len() > MAX_TEXT_INPUT_BYTES {
        return (Vec::new(), 0, 0);
    }
    let Some(font) = load_ui_font(font_description) else {
        return render_text_to_rgba(text, (2.0 * output_scale).round() as u32, fg);
    };
    if text.is_empty() {
        return (Vec::new(), 0, 0);
    }

    // Line metrics come from the configured font even when a fallback draws a
    // glyph, so rows stay on the same baseline whatever script they mix.
    let scaled = font.as_scaled(pixel_size);
    let ascent = scaled.ascent();
    let natural = natural_height(&font, pixel_size);
    let line_height = natural.max(min_pitch.round());
    let leading = ((line_height - natural) * 0.5).floor();
    // A trailing empty list entry still occupies a complete hit target.
    let lines: Vec<&str> = if min_pitch > 0.0 {
        text.split('\n').collect()
    } else {
        text.lines().collect()
    };
    let mut fonts: Vec<FontArc> = Vec::with_capacity(2);
    let mut sources: Vec<GlyphSource> = Vec::with_capacity(2);
    let mut budget = FontLookupBudget::new();
    let mut shapes = clusters::Shapes::default();
    let resolved: Vec<ResolvedLine> = lines
        .iter()
        .map(|line| {
            let mut resolved = ResolvedLine::default();
            resolved.resolve(
                &mut fonts,
                &mut sources,
                &font,
                line,
                &mut budget,
                &mut shapes,
            );
            resolved
        })
        .collect();

    let advance =
        |font_index: usize, id: GlyphId| fonts[font_index].as_scaled(pixel_size).h_advance(id);
    // Kerning is a property of one font's pairs; across a fallback boundary
    // there is no pair to look up.
    let kern = |previous: Option<(usize, GlyphId)>, font_index: usize, id: GlyphId| match previous {
        Some((prev_index, prev_id)) if prev_index == font_index => {
            fonts[font_index].as_scaled(pixel_size).kern(prev_id, id)
        }
        _ => 0.0,
    };

    let width = resolved
        .iter()
        .map(|line| resolved_line_width(&fonts, line, pixel_size).ceil() as u32)
        .max()
        .unwrap_or(0)
        .saturating_add(TEXT_PAD * 2);
    let height =
        ((line_height * lines.len().max(1) as f32).ceil() as u32).saturating_add(TEXT_PAD * 2);
    // Keep floor/rounding in the logical metric first. Only the texture
    // allocation and glyph outline coverage use the higher output density.
    let logical_width = width as f32;
    let width = (width as f32 * output_scale).ceil() as u32;
    let height = (height as f32 * output_scale).ceil() as u32;
    if width == 0 || height == 0 {
        return (Vec::new(), 0, 0);
    }
    let Some(texture_len) = rgba_texture_len(width, height) else {
        return (Vec::new(), 0, 0);
    };
    let mut pixels = vec![0u8; texture_len];
    for (line_index, line) in resolved.iter().enumerate() {
        let baseline = 2.0 + leading + ascent + line_index as f32 * line_height;
        let mut x = if align_end {
            logical_width - TEXT_PAD as f32 - resolved_line_width(&fonts, line, pixel_size)
        } else {
            TEXT_PAD as f32
        };
        let mut previous = None;
        for &(font_index, id) in &line.glyphs {
            x += kern(previous, font_index, id);
            let glyph = id.with_scale_and_position(
                pixel_size * output_scale,
                point(x * output_scale, baseline * output_scale),
            );
            if let Some(outlined) = fonts[font_index].outline_glyph(glyph.clone()) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, coverage| {
                    let px = bounds.min.x as i32 + gx as i32;
                    let py = bounds.min.y as i32 + gy as i32;
                    if px < 0 || py < 0 || px >= width as i32 || py >= height as i32 {
                        return;
                    }
                    let offset = (py as usize * width as usize + px as usize) * 4;
                    let alpha = (coverage * fg[3] as f32).round().clamp(0.0, 255.0) as u8;
                    if alpha > pixels[offset + 3] {
                        pixels[offset..offset + 3].copy_from_slice(&fg[..3]);
                        pixels[offset + 3] = alpha;
                    }
                });
            } else {
                color::draw(
                    &fonts[font_index],
                    &glyph,
                    &mut pixels,
                    width,
                    height,
                    fg[3],
                );
            }
            x += advance(font_index, id);
            previous = Some((font_index, id));
        }
    }
    (pixels, width, height)
}

#[cfg(test)]
#[test]
fn shell_hub_hidpi_raster_doubles_texture_size_and_keeps_logical_metrics() {
    let message = "JWM Shell\nDo Not Disturb";
    let fg = [255, 255, 255, 255];
    let standard = render_ui_text_to_rgba(message, "DejaVu Sans 11", 18.0, fg);
    let explicit = render_ui_text_to_rgba_at_scale(message, "DejaVu Sans 11", 18.0, 1.0, fg);
    let doubled = render_ui_text_to_rgba_at_scale(message, "DejaVu Sans 11", 18.0, 2.0, fg);
    assert_eq!(standard, explicit);
    let (pixels, width, height) = doubled;
    assert_eq!((width, height), (standard.1 * 2, standard.2 * 2));
    assert!(pixels.chunks_exact(4).any(|p| p[3] != 0));
    assert_eq!(
        render_ui_text_to_rgba_at_scale(message, "DejaVu Sans 11", 18.0, f32::NAN, fg),
        (Vec::new(), 0, 0)
    );
}

/// Glyph width in pixels (before scaling).
pub(crate) const GLYPH_W: u32 = 6;
/// Glyph height in pixels (before scaling).
pub(crate) const GLYPH_H: u32 = 10;

/// Simple 6x10 bitmap font for printable ASCII (32..=126).
/// Each character is 6 columns x 10 rows, stored as 10 bytes (1 byte per row,
/// top 6 bits used). Non-ASCII characters are rendered as '?'.
#[rustfmt::skip]
pub(crate) const FONT_6X10: [u8; 95 * 10] = [
    // Space (32)
    0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,
    // ! (33)
    0x20,0x20,0x20,0x20,0x20,0x20,0x00,0x20,0x00,0x00,
    // " (34)
    0x50,0x50,0x50,0x00,0x00,0x00,0x00,0x00,0x00,0x00,
    // # (35)
    0x50,0x50,0xF8,0x50,0xF8,0x50,0x50,0x00,0x00,0x00,
    // $ (36)
    0x20,0x78,0xA0,0x70,0x28,0xF0,0x20,0x00,0x00,0x00,
    // % (37)
    0xC0,0xC8,0x10,0x20,0x40,0x98,0x18,0x00,0x00,0x00,
    // & (38)
    0x60,0x90,0xA0,0x40,0xA8,0x90,0x68,0x00,0x00,0x00,
    // ' (39)
    0x60,0x20,0x40,0x00,0x00,0x00,0x00,0x00,0x00,0x00,
    // ( (40)
    0x10,0x20,0x40,0x40,0x40,0x20,0x10,0x00,0x00,0x00,
    // ) (41)
    0x40,0x20,0x10,0x10,0x10,0x20,0x40,0x00,0x00,0x00,
    // * (42)
    0x00,0x20,0xA8,0x70,0xA8,0x20,0x00,0x00,0x00,0x00,
    // + (43)
    0x00,0x20,0x20,0xF8,0x20,0x20,0x00,0x00,0x00,0x00,
    // , (44)
    0x00,0x00,0x00,0x00,0x00,0x60,0x20,0x40,0x00,0x00,
    // - (45)
    0x00,0x00,0x00,0xF8,0x00,0x00,0x00,0x00,0x00,0x00,
    // . (46)
    0x00,0x00,0x00,0x00,0x00,0x60,0x60,0x00,0x00,0x00,
    // / (47)
    0x00,0x08,0x10,0x20,0x40,0x80,0x00,0x00,0x00,0x00,
    // 0 (48)
    0x70,0x88,0x98,0xA8,0xC8,0x88,0x70,0x00,0x00,0x00,
    // 1 (49)
    0x20,0x60,0x20,0x20,0x20,0x20,0x70,0x00,0x00,0x00,
    // 2 (50)
    0x70,0x88,0x08,0x10,0x20,0x40,0xF8,0x00,0x00,0x00,
    // 3 (51)
    0xF8,0x10,0x20,0x10,0x08,0x88,0x70,0x00,0x00,0x00,
    // 4 (52)
    0x10,0x30,0x50,0x90,0xF8,0x10,0x10,0x00,0x00,0x00,
    // 5 (53)
    0xF8,0x80,0xF0,0x08,0x08,0x88,0x70,0x00,0x00,0x00,
    // 6 (54)
    0x30,0x40,0x80,0xF0,0x88,0x88,0x70,0x00,0x00,0x00,
    // 7 (55)
    0xF8,0x08,0x10,0x20,0x40,0x40,0x40,0x00,0x00,0x00,
    // 8 (56)
    0x70,0x88,0x88,0x70,0x88,0x88,0x70,0x00,0x00,0x00,
    // 9 (57)
    0x70,0x88,0x88,0x78,0x08,0x10,0x60,0x00,0x00,0x00,
    // : (58)
    0x00,0x60,0x60,0x00,0x60,0x60,0x00,0x00,0x00,0x00,
    // ; (59)
    0x00,0x60,0x60,0x00,0x60,0x20,0x40,0x00,0x00,0x00,
    // < (60)
    0x10,0x20,0x40,0x80,0x40,0x20,0x10,0x00,0x00,0x00,
    // = (61)
    0x00,0x00,0xF8,0x00,0xF8,0x00,0x00,0x00,0x00,0x00,
    // > (62)
    0x40,0x20,0x10,0x08,0x10,0x20,0x40,0x00,0x00,0x00,
    // ? (63)
    0x70,0x88,0x08,0x10,0x20,0x00,0x20,0x00,0x00,0x00,
    // @ (64)
    0x70,0x88,0xB8,0xA8,0xB8,0x80,0x70,0x00,0x00,0x00,
    // A (65)
    0x70,0x88,0x88,0xF8,0x88,0x88,0x88,0x00,0x00,0x00,
    // B (66)
    0xF0,0x88,0x88,0xF0,0x88,0x88,0xF0,0x00,0x00,0x00,
    // C (67)
    0x70,0x88,0x80,0x80,0x80,0x88,0x70,0x00,0x00,0x00,
    // D (68)
    0xE0,0x90,0x88,0x88,0x88,0x90,0xE0,0x00,0x00,0x00,
    // E (69)
    0xF8,0x80,0x80,0xF0,0x80,0x80,0xF8,0x00,0x00,0x00,
    // F (70)
    0xF8,0x80,0x80,0xF0,0x80,0x80,0x80,0x00,0x00,0x00,
    // G (71)
    0x70,0x88,0x80,0xB8,0x88,0x88,0x78,0x00,0x00,0x00,
    // H (72)
    0x88,0x88,0x88,0xF8,0x88,0x88,0x88,0x00,0x00,0x00,
    // I (73)
    0x70,0x20,0x20,0x20,0x20,0x20,0x70,0x00,0x00,0x00,
    // J (74)
    0x38,0x10,0x10,0x10,0x10,0x90,0x60,0x00,0x00,0x00,
    // K (75)
    0x88,0x90,0xA0,0xC0,0xA0,0x90,0x88,0x00,0x00,0x00,
    // L (76)
    0x80,0x80,0x80,0x80,0x80,0x80,0xF8,0x00,0x00,0x00,
    // M (77)
    0x88,0xD8,0xA8,0xA8,0x88,0x88,0x88,0x00,0x00,0x00,
    // N (78)
    0x88,0xC8,0xA8,0x98,0x88,0x88,0x88,0x00,0x00,0x00,
    // O (79)
    0x70,0x88,0x88,0x88,0x88,0x88,0x70,0x00,0x00,0x00,
    // P (80)
    0xF0,0x88,0x88,0xF0,0x80,0x80,0x80,0x00,0x00,0x00,
    // Q (81)
    0x70,0x88,0x88,0x88,0xA8,0x90,0x68,0x00,0x00,0x00,
    // R (82)
    0xF0,0x88,0x88,0xF0,0xA0,0x90,0x88,0x00,0x00,0x00,
    // S (83)
    0x78,0x80,0x80,0x70,0x08,0x08,0xF0,0x00,0x00,0x00,
    // T (84)
    0xF8,0x20,0x20,0x20,0x20,0x20,0x20,0x00,0x00,0x00,
    // U (85)
    0x88,0x88,0x88,0x88,0x88,0x88,0x70,0x00,0x00,0x00,
    // V (86)
    0x88,0x88,0x88,0x88,0x88,0x50,0x20,0x00,0x00,0x00,
    // W (87)
    0x88,0x88,0x88,0xA8,0xA8,0xD8,0x88,0x00,0x00,0x00,
    // X (88)
    0x88,0x88,0x50,0x20,0x50,0x88,0x88,0x00,0x00,0x00,
    // Y (89)
    0x88,0x88,0x50,0x20,0x20,0x20,0x20,0x00,0x00,0x00,
    // Z (90)
    0xF8,0x08,0x10,0x20,0x40,0x80,0xF8,0x00,0x00,0x00,
    // [ (91)
    0x70,0x40,0x40,0x40,0x40,0x40,0x70,0x00,0x00,0x00,
    // \ (92)
    0x00,0x80,0x40,0x20,0x10,0x08,0x00,0x00,0x00,0x00,
    // ] (93)
    0x70,0x10,0x10,0x10,0x10,0x10,0x70,0x00,0x00,0x00,
    // ^ (94)
    0x20,0x50,0x88,0x00,0x00,0x00,0x00,0x00,0x00,0x00,
    // _ (95)
    0x00,0x00,0x00,0x00,0x00,0x00,0xF8,0x00,0x00,0x00,
    // ` (96)
    0x40,0x20,0x10,0x00,0x00,0x00,0x00,0x00,0x00,0x00,
    // a (97)
    0x00,0x00,0x70,0x08,0x78,0x88,0x78,0x00,0x00,0x00,
    // b (98)
    0x80,0x80,0xB0,0xC8,0x88,0x88,0xF0,0x00,0x00,0x00,
    // c (99)
    0x00,0x00,0x70,0x80,0x80,0x88,0x70,0x00,0x00,0x00,
    // d (100)
    0x08,0x08,0x68,0x98,0x88,0x88,0x78,0x00,0x00,0x00,
    // e (101)
    0x00,0x00,0x70,0x88,0xF8,0x80,0x70,0x00,0x00,0x00,
    // f (102)
    0x30,0x48,0x40,0xE0,0x40,0x40,0x40,0x00,0x00,0x00,
    // g (103)
    0x00,0x00,0x78,0x88,0x78,0x08,0x70,0x00,0x00,0x00,
    // h (104)
    0x80,0x80,0xB0,0xC8,0x88,0x88,0x88,0x00,0x00,0x00,
    // i (105)
    0x20,0x00,0x60,0x20,0x20,0x20,0x70,0x00,0x00,0x00,
    // j (106)
    0x10,0x00,0x30,0x10,0x10,0x90,0x60,0x00,0x00,0x00,
    // k (107)
    0x80,0x80,0x90,0xA0,0xC0,0xA0,0x90,0x00,0x00,0x00,
    // l (108)
    0x60,0x20,0x20,0x20,0x20,0x20,0x70,0x00,0x00,0x00,
    // m (109)
    0x00,0x00,0xD0,0xA8,0xA8,0x88,0x88,0x00,0x00,0x00,
    // n (110)
    0x00,0x00,0xB0,0xC8,0x88,0x88,0x88,0x00,0x00,0x00,
    // o (111)
    0x00,0x00,0x70,0x88,0x88,0x88,0x70,0x00,0x00,0x00,
    // p (112)
    0x00,0x00,0xF0,0x88,0xF0,0x80,0x80,0x00,0x00,0x00,
    // q (113)
    0x00,0x00,0x68,0x98,0x78,0x08,0x08,0x00,0x00,0x00,
    // r (114)
    0x00,0x00,0xB0,0xC8,0x80,0x80,0x80,0x00,0x00,0x00,
    // s (115)
    0x00,0x00,0x78,0x80,0x70,0x08,0xF0,0x00,0x00,0x00,
    // t (116)
    0x40,0x40,0xE0,0x40,0x40,0x48,0x30,0x00,0x00,0x00,
    // u (117)
    0x00,0x00,0x88,0x88,0x88,0x98,0x68,0x00,0x00,0x00,
    // v (118)
    0x00,0x00,0x88,0x88,0x88,0x50,0x20,0x00,0x00,0x00,
    // w (119)
    0x00,0x00,0x88,0x88,0xA8,0xA8,0x50,0x00,0x00,0x00,
    // x (120)
    0x00,0x00,0x88,0x50,0x20,0x50,0x88,0x00,0x00,0x00,
    // y (121)
    0x00,0x00,0x88,0x88,0x78,0x08,0x70,0x00,0x00,0x00,
    // z (122)
    0x00,0x00,0xF8,0x10,0x20,0x40,0xF8,0x00,0x00,0x00,
    // { (123)
    0x10,0x20,0x20,0x40,0x20,0x20,0x10,0x00,0x00,0x00,
    // | (124)
    0x20,0x20,0x20,0x20,0x20,0x20,0x20,0x00,0x00,0x00,
    // } (125)
    0x40,0x20,0x20,0x10,0x20,0x20,0x40,0x00,0x00,0x00,
    // ~ (126)
    0x00,0x40,0xA8,0x10,0x00,0x00,0x00,0x00,0x00,0x00,
];

/// Rasterize a multi-line ASCII string into an RGBA pixel buffer.
///
/// Returns `(pixels, width, height)`. Transparent background, foreground
/// colour set by `fg`. Each glyph is rendered at `scale`x magnification
/// (e.g. `scale = 2` gives 12x20 effective pixels per character).
pub(crate) fn render_text_to_rgba(text: &str, scale: u32, fg: [u8; 4]) -> (Vec<u8>, u32, u32) {
    if text.len() > MAX_TEXT_INPUT_BYTES {
        return (Vec::new(), 0, 0);
    }
    let Some(char_w) = GLYPH_W.checked_mul(scale) else {
        return (Vec::new(), 0, 0);
    };
    let Some(char_h) = GLYPH_H.checked_mul(scale) else {
        return (Vec::new(), 0, 0);
    };

    let lines: Vec<&str> = text.split('\n').collect();
    let Some(max_cols) = lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .and_then(|columns| u32::try_from(columns).ok())
    else {
        return (Vec::new(), 0, 0);
    };
    let Ok(num_lines) = u32::try_from(lines.len()) else {
        return (Vec::new(), 0, 0);
    };

    let Some(img_w) = max_cols.checked_mul(char_w) else {
        return (Vec::new(), 0, 0);
    };
    let Some(img_h) = num_lines.checked_mul(char_h) else {
        return (Vec::new(), 0, 0);
    };
    if img_w == 0 || img_h == 0 {
        return (Vec::new(), 0, 0);
    }

    let Some(texture_len) = rgba_texture_len(img_w, img_h) else {
        return (Vec::new(), 0, 0);
    };
    let mut pixels = vec![0u8; texture_len];

    for (line_idx, line) in lines.iter().enumerate() {
        for (ci, ch) in line.chars().enumerate() {
            let glyph_idx = if (32..=126).contains(&(ch as u32)) {
                (ch as u32 - 32) as usize
            } else {
                ('?' as u32 - 32) as usize
            };
            let glyph = &FONT_6X10[glyph_idx * 10..(glyph_idx + 1) * 10];

            let base_x = ci as u32 * char_w;
            let base_y = line_idx as u32 * char_h;

            for row in 0..GLYPH_H {
                let bits = glyph[row as usize];
                for col in 0..GLYPH_W {
                    if bits & (0x80 >> col) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                let px = base_x + col * scale + sx;
                                let py = base_y + row * scale + sy;
                                if px < img_w && py < img_h {
                                    let idx = ((py * img_w + px) * 4) as usize;
                                    pixels[idx] = fg[0];
                                    pixels[idx + 1] = fg[1];
                                    pixels[idx + 2] = fg[2];
                                    pixels[idx + 3] = fg[3];
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    (pixels, img_w, img_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_stops_follow_raster_advances_including_kerning_and_bitmap_fallback() {
        let fallback = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        for font in ["Sans", &fallback] {
            for text in [" AVATAR ", "e\u{301} 中文 👩🏽‍💻 🇨🇳", "가나다"] {
                for scale in [1., 1.25, 1.5, 2., 4.] {
                    let stops = ui_caret_stops(text, font, 18., scale);
                    let indices = text
                        .grapheme_indices(true)
                        .map(|(i, _)| i)
                        .chain([text.len()]);
                    assert!(stops.iter().map(|(i, _)| *i).eq(indices));
                    assert!(stops.windows(2).all(|pair| pair[0].1 <= pair[1].1));
                    let (_, w, _) = render_ui_rows(text, font, 18., scale, [255; 4], 0.);
                    let width = stops[0].1 + stops.last().unwrap().1;
                    let expected = if stops[0].1 == 0. {
                        (width * scale).round()
                    } else {
                        (width.ceil() * scale).ceil()
                    };
                    assert_eq!(w, expected as u32, "{text:?} at {scale}");
                }
            }
        }
    }

    #[test]
    fn unavailable_first_font_does_not_hide_a_later_renderable_candidate() {
        let candidates=parse_font_candidates(b"/fonts/default.woff2\n/fonts/default.woff2\n/fonts/native.ttf\n/fonts/not-needed.ttf\n").unwrap();
        assert_eq!(candidates.len(), 3);
        let mut tried = Vec::new();
        let font = first_usable_candidate(&candidates, |path| {
            tried.push(path.to_owned());
            if path.ends_with("default.woff2") {
                Err(())
            } else {
                Ok(Some("renderable"))
            }
        })
        .unwrap();
        assert_eq!(font, Some("renderable"));
        assert_eq!(tried.len(), 2);
        // A transient file/query error does not become a permanent no-glyph fact.
        assert!(first_usable_candidate::<()>(&candidates, |_| Err(())).is_err());
        assert_eq!(
            first_usable_candidate::<()>(&candidates, |_| Ok(None)).unwrap(),
            None
        );
    }

    #[test]
    fn unsupported_font_revisions_are_skipped_but_io_budget_and_timeout_failures_retry() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "jwm-font-format-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let cache = Mutex::new(HashMap::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut budget = MAX_FONT_FILE_BYTES;
        assert!(load_font_candidate(&path, Some('A'), &mut budget, deadline, &cache).is_err());
        assert!(cache.lock().unwrap().is_empty());
        std::fs::write(&path, b"\x80\x01Type1 PFB fixture bytes").unwrap();
        // A partial supported-format header is uncertain, not a no-glyph fact.
        std::fs::write(&path, [0u8, 1, 0, 0]).unwrap();
        assert!(load_font_candidate(&path, Some('A'), &mut budget, deadline, &cache).is_err());
        assert!(cache.lock().unwrap().is_empty());
        std::fs::write(&path, b"\x80\x01Type1 PFB fixture bytes").unwrap();
        let mut tiny = 1;
        assert!(load_font_candidate(&path, Some('A'), &mut tiny, deadline, &cache).is_err());
        assert!(cache.lock().unwrap().is_empty());
        assert!(
            load_font_candidate(
                &path,
                Some('A'),
                &mut budget,
                Instant::now() - Duration::from_secs(1),
                &cache
            )
            .is_err()
        );
        assert!(cache.lock().unwrap().is_empty());
        assert!(
            load_font_candidate(&path, Some('A'), &mut budget, deadline, &cache)
                .unwrap()
                .is_none()
        );
        assert_eq!(cache.lock().unwrap().len(), 1);
        let mut zero = 0;
        assert!(
            load_font_candidate(&path, Some('A'), &mut zero, deadline, &cache)
                .unwrap()
                .is_none(),
            "a known stable format must not be reread"
        );
        std::fs::write(
            &path,
            b"\x80\x01replacement Type1 PFB bytes are a different length",
        )
        .unwrap();
        assert!(
            load_font_candidate(&path, Some('A'), &mut zero, deadline, &cache).is_err(),
            "changed bytes must retry instead of inheriting an old negative"
        );
        assert!(
            load_font_candidate(&path, Some('A'), &mut budget, deadline, &cache)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unsupported_font_file_cache_remains_bounded() {
        let stamp = FontFileStamp {
            dev: 1,
            ino: 2,
            len: 3,
            modified: (4, 5),
            changed: (6, 7),
        };
        let mut cache = HashMap::new();
        for index in 0..MAX_UNSUPPORTED_FONT_FILES {
            remember_unsupported_font(&mut cache, Path::new(&format!("/font/{index}")), stamp);
        }
        assert_eq!(cache.len(), MAX_UNSUPPORTED_FONT_FILES);
        remember_unsupported_font(&mut cache, Path::new("/font/0"), stamp);
        assert_eq!(cache.len(), MAX_UNSUPPORTED_FONT_FILES);
        remember_unsupported_font(&mut cache, Path::new("/font/new"), stamp);
        assert!(cache.len() <= MAX_UNSUPPORTED_FONT_FILES);
        assert_eq!(cache.get(Path::new("/font/new")), Some(&stamp));
    }

    #[test]
    fn candidate_queries_and_file_attempts_stay_bounded() {
        let output = (0..100)
            .map(|n| format!("/fonts/{n}.ttf\n"))
            .collect::<String>();
        assert_eq!(
            parse_font_candidates(output.as_bytes()).unwrap().len(),
            MAX_FONT_CANDIDATES
        );
        assert!(parse_font_candidates(&vec![b'a'; MAX_FONT_QUERY_OUTPUT_BYTES + 1]).is_err());
        assert!(parse_font_candidates(&[0xff]).is_err());
        assert!(
            parse_font_candidates(b"relative/font.ttf\n\n")
                .unwrap()
                .is_empty()
        );
        let paths = (0..100)
            .map(|n| format!("/fonts/{n}.ttf"))
            .collect::<Vec<_>>();
        let mut attempts = 0;
        assert!(
            first_usable_candidate::<()>(&paths, |_| {
                attempts += 1;
                Ok(None)
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(attempts, MAX_FONT_CANDIDATES);
    }

    #[test]
    fn font_lookup_budget_caps_queries_and_respects_expiry() {
        let mut budget = FontLookupBudget::new();
        for _ in 0..MAX_FALLBACK_QUERIES_PER_TEXT {
            assert!(
                budget
                    .next_timeout()
                    .is_some_and(|timeout| timeout <= FALLBACK_QUERY_BUDGET)
            );
        }
        assert!(budget.next_timeout().is_none());
        let mut expired = FontLookupBudget {
            remaining: MAX_FALLBACK_QUERIES_PER_TEXT,
            deadline: Instant::now(),
        };
        assert!(expired.next_timeout().is_none());
        assert_eq!(expired.remaining, MAX_FALLBACK_QUERIES_PER_TEXT);
    }

    #[test]
    fn nonfinite_font_sizes_use_the_default() {
        for size in ["NaN", "inf", "-inf"] {
            assert_eq!(ui_font_pixel_size(&format!("monospace {size}")), 18.0);
        }
    }

    #[test]
    fn ellipsis_alone_remains_visible_when_no_character_fits() {
        // The overlong description selects the deterministic bitmap fallback
        // without consulting the host's fontconfig or mutating global caches.
        let font = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        let width = measure_ui_text_width("…", &font, 18.0);
        assert_eq!(fit_ui_text("long title", &font, 18.0, width), "…");
        assert_eq!(fit_ui_text_tail("long query", &font, 18.0, width), "…");
        assert_eq!(fit_ui_text("long title", &font, 18.0, width - 1), "");
    }

    #[test]
    fn empty_string_yields_no_pixels() {
        let (px, w, h) = render_text_to_rgba("", 2, [255, 255, 255, 255]);
        assert!(px.is_empty());
        assert_eq!((w, h), (0, 0));
    }

    #[test]
    fn rgba_texture_budget_checks_dimensions_bytes_and_overflow() {
        assert_eq!(rgba_texture_len(1, 1), Some(4));
        assert_eq!(rgba_texture_len(4096, 4096), Some(MAX_TEXT_TEXTURE_BYTES));
        assert!(rgba_texture_len(4097, 4096).is_none());
        assert!(rgba_texture_len(MAX_TEXT_TEXTURE_DIMENSION + 1, 1).is_none());
        assert!(rgba_texture_len(u32::MAX, u32::MAX).is_none());
    }

    #[test]
    fn oversized_raster_inputs_return_an_empty_texture() {
        let oversized = "x".repeat(MAX_TEXT_INPUT_BYTES + 1);
        assert_eq!(
            render_text_to_rgba(&oversized, 1, [255; 4]),
            (Vec::new(), 0, 0)
        );
        assert_eq!(
            render_ui_text_to_rgba(&oversized, "monospace 11", 18.0, [255; 4]),
            (Vec::new(), 0, 0)
        );
        assert_eq!(
            render_text_to_rgba("x", u32::MAX, [255; 4]),
            (Vec::new(), 0, 0)
        );
    }

    /// The font behind these is whatever the machine has, so the assertions
    /// are about the contract rather than about pixel counts.
    const FIT_FONT: &str = "monospace 11";

    #[test]
    fn text_that_fits_is_returned_whole() {
        let text = "kitty";
        let width = measure_ui_text_width(text, FIT_FONT, 12.0);
        assert_eq!(fit_ui_text(text, FIT_FONT, 12.0, width), text);
        assert_eq!(fit_ui_text(text, FIT_FONT, 12.0, width + 100), text);
    }

    #[test]
    fn a_long_title_is_cut_to_the_budget_with_an_ellipsis() {
        let text = "a very long window title that no tab cell could ever hold";
        let full = measure_ui_text_width(text, FIT_FONT, 12.0);
        let budget = full / 4;
        let fitted = fit_ui_text(text, FIT_FONT, 12.0, budget);
        assert!(fitted.len() < text.len());
        assert!(fitted.ends_with('…'), "{fitted:?} should be elided");
        assert!(measure_ui_text_width(&fitted, FIT_FONT, 12.0) <= budget);
    }

    #[test]
    fn a_budget_too_small_for_anything_yields_nothing() {
        assert_eq!(fit_ui_text("anything", FIT_FONT, 12.0, 0), "");
        assert_eq!(fit_ui_text("", FIT_FONT, 12.0, 500), "");
        assert_eq!(fit_ui_text("   ", FIT_FONT, 12.0, 500), "");
    }

    /// A title is drawn on one line and measured on one line, so the newline a
    /// client is free to put in `WM_NAME` has to be gone before either.
    #[test]
    fn whitespace_is_collapsed_onto_a_single_line() {
        assert_eq!(
            fit_ui_text("  two\n\tlines  ", FIT_FONT, 12.0, 100_000),
            "two lines"
        );
    }

    #[test]
    fn title_probes_stop_before_the_hidden_suffix_and_keep_utf8_boundaries() {
        let input = format!("标题{}{}", "界".repeat(126), "hidden ".repeat(4000));
        let mut measured = Vec::new();
        let prefix = overflowing_span(&input, false, 16., 160, |probe| {
            assert!(probe.starts_with("标题"));
            assert!(!probe.contains("hidden"));
            let n = probe.chars().count();
            measured.push(n);
            n <= 64
        });
        assert_eq!(measured, [64, 128]);
        assert_eq!(prefix.unwrap().chars().count(), 128);

        let font = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        let text = format!("标题{}", "界".repeat(127));
        for columns in [1, 63, 64, 65, 127, 128, 129, 130] {
            let fitted = fit_ui_text(&text, &font, 64., columns * GLYPH_W * 2);
            let expected = match columns {
                1 => "…".to_owned(),
                129.. => text.clone(),
                _ => format!("标题{}…", "界".repeat(columns as usize - 3)),
            };
            assert_eq!(fitted, expected);
        }
    }

    #[test]
    fn reused_measurements_match_standalone_widths_for_shrinking_and_growing_labels() {
        let mut budget = FontLookupBudget::new();
        let mut measure = width_measurer("DejaVu Sans 11", 17.5, &mut budget);
        for text in ["AVTo WiFi", "…", "AV…", "…To WiFi", "i", "a longer title"] {
            assert_eq!(
                measure(text),
                measure_ui_text_width(text, "DejaVu Sans 11", 17.5),
                "{text}"
            );
        }
    }

    #[test]
    fn long_queries_measure_only_the_suffix_needed_to_bound_the_search() {
        let input = format!("{}搜索", "hidden ".repeat(4000));
        let mut measured = Vec::new();
        let tail = overflowing_span(&input, true, 16., 160, |probe| {
            assert!(probe.ends_with("搜索"));
            let n = probe.chars().count();
            measured.push(n);
            n <= 64
        });
        assert_eq!(measured, [64, 128]);
        assert_eq!(tail.unwrap().chars().count(), 128);

        // Use fixed-width bitmap metrics to check both sides of each probe
        // boundary and the exact-fit case without depending on system fonts.
        let font = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        let text = format!("{}搜索", "界".repeat(127));
        for columns in [1, 63, 64, 65, 127, 128, 129, 130] {
            let fitted = fit_ui_text_tail(&text, &font, 16., columns * GLYPH_W * 2);
            let expected = match columns {
                1 => "…".to_owned(),
                129.. => text.clone(),
                _ => format!("…{}搜索", "界".repeat(columns as usize - 3)),
            };
            assert_eq!(fitted, expected);
        }
    }

    #[test]
    fn a_query_fit_keeps_the_caret_end_visible() {
        let text = "search for a very long application name_";
        let full = measure_ui_text_width(text, FIT_FONT, 12.0);
        let budget = full / 3;
        let fitted = fit_ui_text_tail(text, FIT_FONT, 12.0, budget);
        assert!(fitted.starts_with('…'), "{fitted:?}");
        assert!(
            fitted.ends_with('_'),
            "the caret end disappeared: {fitted:?}"
        );
        assert!(measure_ui_text_width(&fitted, FIT_FONT, 12.0) <= budget);
    }

    #[test]
    fn ellipses_keep_the_complete_cluster_on_either_side_of_the_cut() {
        let desc = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        for glyph in ["👩🏽‍💻", "🇨🇳", "e\u{301}", "葛\u{e0100}", "한"] {
            let text = format!("A{glyph}B");
            let chars = glyph.chars().count() as u32;
            for columns in 2..chars + 2 {
                let width = columns * GLYPH_W * 2;
                assert_eq!(fit_ui_text(&text, &desc, 18., width), "A…");
                assert_eq!(fit_ui_text_tail(&text, &desc, 18., width), "…B");
            }
        }
    }

    #[test]
    fn wrapped_labels_retain_raw_values_and_never_orphan_joiners_or_accents() {
        let bitmap = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        for desc in [bitmap.as_str(), "DejaVu Sans 11"] {
            for words in [true, false] {
                let text = "A👩🏽‍💻🇨🇳e\u{301}葛\u{e0100}한";
                let lines = wrap_paragraph(text, desc, 18., 1, words);
                assert_eq!(lines, text.graphemes(true).collect::<Vec<_>>());
                assert_eq!(lines.concat(), text);
                let long = format!("z{}", "\u{301}".repeat(600));
                let lines = wrap_paragraph(&long, desc, 18., 120, words);
                assert_eq!(lines.concat(), long);
                assert!(lines.iter().all(|line| line.chars().count() <= 256));
            }
        }
    }

    #[test]
    fn wrapping_at_a_word_boundary_must_not_overflow_the_next_line() {
        let desc = "DejaVu Sans 11";
        for width in [24, 36, 48, 72, 96] {
            for text in [
                "foo 한bar\u{301} 👩🏽‍💻，音乐 世界",
                "i WWWWW long/path/to/file",
            ] {
                let rows = wrap_paragraph(text, desc, 18., width, true);
                assert_eq!(rows.concat(), text);
                for row in rows {
                    assert!(
                        measure_ui_text_width(&row, desc, 18.) <= width
                            || row.graphemes(true).count() == 1,
                        "{width}: {row}"
                    );
                }
            }
        }
    }

    #[test]
    fn installed_color_strikes_have_ink_and_use_the_measured_logical_advance() {
        // The font is optional. Decoder and layout tests do not
        // require an installed emoji face.
        let desc = "Noto Color Emoji 11";
        let Some(font) = load_ui_font(desc) else {
            return;
        };
        let base = font.glyph_id('👩');
        if base.0 == 0
            || !matches!(
                font.glyph_raster_image2(base, 18)
                    .map(|strike| strike.format),
                Some(ab_glyph::GlyphImageFormat::Png)
            )
        {
            return;
        }
        let fg = [1, 2, 3, 137];
        for text in ["👩", "👩🏽‍💻", "🇨🇳"] {
            let logical = measure_ui_text_width(text, desc, 18.);
            for scale in [1.0, 1.25, 2.0, 4.0] {
                let (pixels, width, _) =
                    render_ui_text_to_rgba_at_scale(text, desc, 18., scale, fg);
                assert_eq!(width, (logical as f32 * scale).ceil() as u32);
                assert!(
                    pixels
                        .chunks_exact(4)
                        .any(|p| p[3] != 0 && p[..3] != fg[..3])
                );
                assert!(pixels.chunks_exact(4).all(|p| p[3] <= fg[3]));
            }
        }
    }

    #[test]
    fn a_fitted_block_keeps_rows_and_leading_alignment() {
        let text = "  first row that is deliberately much too long\n\n    indented second row";
        let budget = measure_ui_text_width("  first row", FIT_FONT, 12.0);
        let fitted = fit_ui_text_lines(text, FIT_FONT, 12.0, budget);
        let rows: Vec<&str> = fitted.split('\n').collect();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("  "), "alignment lost: {:?}", rows[0]);
        assert!(rows[1].is_empty(), "empty row lost: {:?}", rows[1]);
        assert!(rows[2].starts_with("    "), "alignment lost: {:?}", rows[2]);
        for row in rows.into_iter().filter(|row| !row.is_empty()) {
            assert!(measure_ui_text_width(row, FIT_FONT, 12.0) <= budget);
        }
    }

    #[test]
    fn dimensions_track_glyph_grid_and_scale() {
        let (px, w, h) = render_text_to_rgba("AB", 3, [1, 2, 3, 4]);
        assert_eq!(w, 2 * GLYPH_W * 3);
        assert_eq!(h, GLYPH_H * 3);
        assert_eq!(px.len() as u32, w * h * 4);
    }

    #[test]
    fn font_cache_keys_borrow_normal_names_and_fold_internal_whitespace() {
        for (description, expected) in [
            ("DejaVu Sans 18", "DejaVu Sans"),
            (" Noto Sans CJK SC Medium oblique 11.5 ", "Noto Sans CJK SC"),
            ("字体 BOLD 12", "字体"),
            ("Font 21 12", "Font 21"),
            ("  Book 9", "monospace"),
            ("", "monospace"),
        ] {
            let family = ui_font_family(description);
            assert!(matches!(family, Cow::Borrowed(_)));
            assert_eq!(family, expected);
        }
        assert_eq!(
            ui_font_family("  Noto\tSans \u{2003} CJK  SC  Semibold  13"),
            "Noto Sans CJK SC"
        );
        assert_eq!(ui_font_family("Boldish Medium 14"), "Boldish");
    }

    #[test]
    fn xft_style_font_description_splits_family_and_size() {
        assert_eq!(
            ui_font_family("SauceCodePro Nerd Font Regular 11"),
            "SauceCodePro Nerd Font"
        );
        assert_eq!(
            ui_font_pixel_size("SauceCodePro Nerd Font Regular 11"),
            17.6
        );
    }

    #[test]
    fn font_files_are_regular_and_bounded_before_parsing() {
        let path =
            std::env::temp_dir().join(format!("jwm-compositor-font-bound-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let payload = vec![0x5a; 17];
        std::fs::write(&path, &payload).unwrap();

        assert_eq!(
            read_regular_file_bounded(&path, payload.len()),
            Some(payload)
        );
        assert!(read_regular_file_bounded(&path, 16).is_none());
        assert!(read_regular_file_bounded(std::env::temp_dir().as_path(), 16).is_none());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn font_lookup_caches_have_hard_entry_limits() {
        let mut fonts = HashMap::new();
        for index in 0..MAX_UI_FONT_CACHE_ENTRIES + 2 {
            cache_ui_font_entry(&mut fonts, format!("font-{index}"), None);
        }
        assert!(fonts.len() <= MAX_UI_FONT_CACHE_ENTRIES);
        assert!(fonts.contains_key(&format!("font-{}", MAX_UI_FONT_CACHE_ENTRIES + 1)));

        let mut misses = HashSet::new();
        for codepoint in 0..MAX_FALLBACK_MISS_CACHE_ENTRIES as u32 + 2 {
            remember_fallback_miss_in(
                &mut misses,
                FallbackRequest::Character(char::from_u32(codepoint).unwrap()),
            );
        }
        remember_fallback_miss_in(&mut misses, FallbackRequest::ColorBitmap);
        assert!(misses.len() <= MAX_FALLBACK_MISS_CACHE_ENTRIES);
        assert!(misses.contains(&FallbackRequest::ColorBitmap));
        assert!(misses.contains(&FallbackRequest::Character(
            char::from_u32(MAX_FALLBACK_MISS_CACHE_ENTRIES as u32 + 1).unwrap()
        )));
    }

    #[test]
    fn oversized_font_descriptions_skip_fontconfig_and_caching() {
        let oversized = "x".repeat(MAX_FONT_DESCRIPTION_BYTES + 1);
        assert!(load_ui_font(&oversized).is_none());
    }

    #[test]
    fn multiline_uses_widest_line_and_line_count() {
        let (_, w, h) = render_text_to_rgba("a\nbcd", 1, [0; 4]);
        assert_eq!(w, 3 * GLYPH_W); // widest line is "bcd"
        assert_eq!(h, 2 * GLYPH_H); // two lines
    }

    #[test]
    fn set_pixels_use_foreground_color_others_transparent() {
        // 'A' has set bits, space does not.
        let fg = [10, 20, 30, 40];
        let (px, _, _) = render_text_to_rgba("A", 1, fg);
        assert!(
            px.chunks_exact(4).any(|p| p == fg),
            "expected some fg pixels"
        );
        assert!(
            px.chunks_exact(4).any(|p| p == [0, 0, 0, 0]),
            "expected some transparent pixels"
        );
    }

    #[test]
    fn charset_patterns_ask_fontconfig_by_codepoint() {
        assert_eq!(charset_pattern('\u{4e2d}'), ":charset=4e2d");
        assert_eq!(charset_pattern('A'), ":charset=41");
        // Astral-plane characters (emoji) use their full codepoint.
        assert_eq!(charset_pattern('\u{1f600}'), ":charset=1f600");
    }

    #[test]
    fn glyph_sources_are_comparable_identities() {
        // Resolution keys fonts by source rather than by handle, so the
        // comparison has to distinguish the slots.
        assert_eq!(GlyphSource::Primary, GlyphSource::Primary);
        assert_ne!(GlyphSource::Primary, GlyphSource::Fallback(0));
        assert_ne!(GlyphSource::Fallback(0), GlyphSource::Fallback(1));
        assert_ne!(GlyphSource::Missing, GlyphSource::Primary);
    }

    #[test]
    fn non_ascii_falls_back_to_question_mark() {
        // A lone '?' and a non-ASCII char must rasterize to the same glyph.
        let (q, _, _) = render_text_to_rgba("?", 1, [255; 4]);
        let (non_ascii, _, _) = render_text_to_rgba("\u{2603}", 1, [255; 4]); // snowman
        assert_eq!(q, non_ascii);
    }
}
