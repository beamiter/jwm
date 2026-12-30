//! Clipboard history.
//!
//! What the compositor remembers of the clipboard, and what it refuses to
//! remember. The backends differ completely — X11 needs XFIXES monitoring and
//! selection ownership, Wayland reads its own data device — so everything
//! they share lives here: the bounded store, deduplication, the previews and
//! the type-to-filter match the picker renders, and the rules that keep
//! secrets out.
//!
//! The history is **memory only**. It is never written to disk and does not
//! survive a restart; a clipboard manager that persisted passwords to a file
//! would be a liability, not a feature. Text and PNG shares one newest-first
//! list; remote image payloads remain out of scope. JPEG/BMP/WebP/GIF/TIFF/AVIF
//! offers are decoded into PNG under the image history cap before recording.
//! HEIC/HEIF and JPEG XL are skipped: the bundled `image` crate has no
//! decoder for those formats.

mod json;
mod link;
mod measure;
mod multiline;
mod selection;
use super::search_terms::{
    Comparison, NFC, age_seconds, directional_control, lowercase_key, pop_grapheme,
};
use crate::backend::api::{ClipboardAction, ClipboardPreview, ClipboardScope, ColorFormat};
use crate::config::CONFIG;
use measure::Metric;
pub use selection::ClipboardSelection;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::VecDeque;
use std::sync::OnceLock;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

/// Entries kept before the oldest is dropped.
pub const MAX_ENTRIES: usize = 50;
/// Total retained payload bytes. A count-only cap would retain up to 200 MiB
/// of encoded screenshots; keep recent copies without growing that footprint.
/// This excludes backend offers, decoded thumbnails and allocation metadata.
pub const MAX_HISTORY_BYTES: usize = 32 * 1024 * 1024;
/// Longest preview drawn in the picker.
const MAX_PREVIEW_CHARS: usize = 72;
/// What may be recorded and which type to ask for are judged from MIME names
/// alone, so the backends share those rules rather than reimplementing them.
pub use crate::backend::clipboard_offer::{
    MAX_IMAGE_HISTORY_BYTES, MAX_TEXT_BYTES, is_secret, preferred_image_mime, preferred_text_mime,
};

/// One remembered clipboard payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEntry {
    Text {
        text: String,
        /// Wall-clock milliseconds when it was captured.
        captured_unix_ms: u64,
    },
    Png {
        bytes: Vec<u8>,
        width: Option<u32>,
        height: Option<u32>,
        /// Wall-clock milliseconds when it was captured.
        captured_unix_ms: u64,
    },
}

impl ClipboardEntry {
    fn payload_bytes(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Png { bytes, .. } => bytes.len(),
        }
    }

    #[must_use]
    pub fn captured_unix_ms(&self) -> u64 {
        match self {
            Self::Text {
                captured_unix_ms, ..
            }
            | Self::Png {
                captured_unix_ms, ..
            } => *captured_unix_ms,
        }
    }

    fn set_captured_unix_ms(&mut self, now_unix_ms: u64) {
        match self {
            Self::Text {
                captured_unix_ms, ..
            }
            | Self::Png {
                captured_unix_ms, ..
            } => *captured_unix_ms = now_unix_ms,
        }
    }
}

// A recopy moves the same item, including its pin. Session-local identity
// never uses clipboard data or a wall clock (copies can share a timestamp).
#[derive(Debug)]
struct StoredCopy {
    id: u64,
    pinned: bool,
    payload: ClipboardEntry,
    // The payload never changes. Recopying only moves it and updates its
    // timestamp. Keep the small, content-derived facts with the original
    // until eviction. Never retain another copy of the text or image.
    row_info: OnceLock<RowInfo>,
    link: OnceLock<bool>,
    multiline: OnceLock<bool>,
    // Only bounded action labels, never the excerpt or a set of copied lines.
    text_actions: OnceLock<Option<Box<ClipboardPreview>>>,
    search: SearchFacts,
}

#[derive(Debug)]
struct RowInfo {
    shape: String,
    icon: Option<String>,
}

impl StoredCopy {
    // Keep only the answers. Both predicates can scan a large copy, even
    // one rejected before any preview or row metadata would be requested.
    fn is_link(&self) -> bool {
        *self.link.get_or_init(
            || matches!(&self.payload, ClipboardEntry::Text { text, .. } if web_link(text)),
        )
    }

    fn link_info(&self) -> Option<&link::Link> {
        let ClipboardEntry::Text { text, .. } = &self.payload else {
            return None;
        };
        self.search
            .link
            .get_or_init(|| link::Link::parse(text))
            .as_ref()
    }

    fn is_multiline(&self) -> bool {
        *self.multiline.get_or_init(|| {
            if let Some(&lines) = self.search.lines.get() {
                return lines > 1;
            }
            matches!(&self.payload, ClipboardEntry::Text { text, .. } if text.lines().nth(1).is_some())
        })
    }

    // Keep the duplicate-lines filter in sync with F3. Do not build a
    // detail excerpt or clone labels when testing the rest of the history.
    fn text_actions(&self) -> Option<&ClipboardPreview> {
        let ClipboardEntry::Text { text, .. } = &self.payload else {
            return None;
        };
        self.text_actions
            .get_or_init(|| {
                multiline::Multiline::parse(text).map(|lines| Box::new(lines.preview(self.id)))
            })
            .as_deref()
    }

    fn single_actions(&self, text: &str) -> Option<ClipboardPreview> {
        let multiline = self.text_actions();
        if self
            .search
            .json
            .get_or_init(|| JsonKind::parse(text))
            .is_none()
        {
            return multiline.cloned();
        }
        let json = *self
            .search
            .json_actions
            .get_or_init(|| json::layout(text, None));
        if !json.contains(&true) {
            return multiline.cloned();
        }
        let mut preview = multiline.cloned().unwrap_or(ClipboardPreview {
            id: self.id,
            order: None,
            swatch: None,
            cleaned_link: None,
            actions: [None, None, None],
            json,
            shortcuts: ClipboardPreview::SINGLE_SHORTCUTS,
        });
        preview.json = json;
        Some(preview)
    }

    fn row_info(&self) -> &RowInfo {
        self.row_info.get_or_init(|| match &self.payload {
            ClipboardEntry::Text { text, .. } => RowInfo {
                shape: text_shape(text, &self.search, false),
                icon: None,
            },
            ClipboardEntry::Png { bytes, .. } => RowInfo {
                shape: format_byte_size(bytes.len()),
                icon: (!bytes.is_empty())
                    .then(|| crate::backend::compositor_common::row_icons::memory_icon_key(bytes)),
            },
        })
    }
}

/// Clearing always applies to the full history, independent of the picker filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardClearScope {
    All,
    Unpinned,
}

/// Bounded clipboard history, newest first, even when the picker groups pins.
#[derive(Debug, Default)]
pub struct ClipboardHistory {
    entries: VecDeque<StoredCopy>,
    next_id: u64,
}

impl ClipboardHistory {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a text copy, returning whether the history changed.
    ///
    /// Copying something already in the history moves it back to the top
    /// rather than adding a duplicate — the list is "what I might paste
    /// next", so recency is the useful order and repeats are noise.
    pub fn record(&mut self, text: &str, now_unix_ms: u64) -> bool {
        if text.len() > MAX_TEXT_BYTES || text.trim().is_empty() {
            return false;
        }
        if let Some(index) = self.entries.iter().position(|entry| match &entry.payload {
            ClipboardEntry::Text { text: existing, .. } => existing == text,
            ClipboardEntry::Png { .. } => false,
        }) {
            return self.reorder_existing(index, now_unix_ms);
        }
        self.make_room_for(text.len());
        self.insert(ClipboardEntry::Text {
            text: text.to_string(),
            captured_unix_ms: now_unix_ms,
        });
        true
    }

    /// Record a PNG copy under the image history cap.
    ///
    /// Empty and oversized payloads are rejected. Byte-identical images are
    /// reordered like text rather than duplicated, so a Wayland screenshot
    /// that both publishes via `wl-copy` and records explicitly collapses to
    /// one newest entry.
    pub fn record_png(&mut self, bytes: &[u8], now_unix_ms: u64) -> bool {
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_HISTORY_BYTES {
            return false;
        }
        if let Some(index) = self.entries.iter().position(|entry| match &entry.payload {
            ClipboardEntry::Png {
                bytes: existing, ..
            } => existing.as_slice() == bytes,
            ClipboardEntry::Text { .. } => false,
        }) {
            return self.reorder_existing(index, now_unix_ms);
        }
        self.make_room_for(bytes.len());
        let (width, height) = png_dimensions(bytes);
        self.insert(ClipboardEntry::Png {
            bytes: bytes.to_vec(),
            width,
            height,
            captured_unix_ms: now_unix_ms,
        });
        true
    }

    fn insert(&mut self, payload: ClipboardEntry) {
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push_front(StoredCopy {
            id: self.next_id,
            pinned: false,
            payload,
            row_info: OnceLock::new(),
            link: OnceLock::new(),
            multiline: OnceLock::new(),
            text_actions: OnceLock::new(),
            search: SearchFacts::default(),
        });
    }

    fn reorder_existing(&mut self, index: usize, now_unix_ms: u64) -> bool {
        if index == 0 {
            // Already the most recent: nothing to reorder.
            if let Some(entry) = self.entries.front_mut() {
                entry.payload.set_captured_unix_ms(now_unix_ms);
            }
            return false;
        }
        let Some(mut entry) = self.entries.remove(index) else {
            return false;
        };
        entry.payload.set_captured_unix_ms(now_unix_ms);
        self.entries.push_front(entry);
        true
    }

    fn make_room_for(&mut self, incoming_bytes: usize) {
        // Scan at most 50 lengths, not payload contents. Computing this avoids
        // a second accounting state that remove/clear/recopy could desynchronize.
        let mut retained_bytes: usize = self.entries().map(ClipboardEntry::payload_bytes).sum();
        // Evict before cloning the new payload, bounding transient history
        // allocation too. Per-entry limits are smaller than the total budget.
        while self.entries.len() >= MAX_ENTRIES
            || retained_bytes + incoming_bytes > MAX_HISTORY_BYTES
        {
            // Pin admission always leaves space for one maximum-size copy.
            let index = self
                .entries
                .iter()
                .rposition(|entry| !entry.pinned)
                .expect("clipboard pins reserve space for a new copy");
            retained_bytes -= self.entries.remove(index).unwrap().payload.payload_bytes();
        }
    }

    /// Newest first. IPC and actions always use these indices.
    pub fn entries(&self) -> impl Iterator<Item = &ClipboardEntry> {
        self.entries.iter().map(|copy| &copy.payload)
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&ClipboardEntry> {
        self.entries.get(index).map(|copy| &copy.payload)
    }

    fn picker_entries(&self) -> impl Iterator<Item = (usize, &StoredCopy)> {
        [true, false].into_iter().flat_map(|pinned| {
            self.entries
                .iter()
                .enumerate()
                .filter(move |(_, copy)| copy.pinned == pinned)
        })
    }

    pub(super) fn filtered_rows<'a>(
        &'a self,
        filter: ClipboardQuery,
        marks: Option<&'a ClipboardSelection>,
    ) -> impl Iterator<Item = (usize, u64, ClipboardRow)> {
        self.picker_entries().filter_map(move |(index, copy)| {
            let row = filter.picker_row(copy, index, marks)?;
            Some((index, copy.id, row))
        })
    }

    pub(crate) fn pinned_by_id(&self, id: u64) -> bool {
        self.entries.iter().any(|copy| copy.id == id && copy.pinned)
    }

    pub(super) fn entry_by_id(&self, id: u64) -> Option<&ClipboardEntry> {
        self.entries
            .iter()
            .find(|copy| copy.id == id)
            .map(|copy| &copy.payload)
    }

    /// Resolve against the stored identity. Recopying or pinning can
    /// change both the history index and the row's position in the picker.
    pub(super) fn detail(
        &self,
        id: u64,
        start: usize,
    ) -> Option<crate::backend::api::PickerDetail> {
        use crate::backend::api::PickerDetail;
        let copy = self.entries.iter().find(|copy| copy.id == id)?;
        let pin = if copy.pinned { "Pinned  ·  " } else { "" };
        let caption = format!("{pin}{}", format_byte_size(copy.payload.payload_bytes()));
        Some(match &copy.payload {
            ClipboardEntry::Text { text, .. } => {
                if let Some(rgba) = parse_color_literal(text) {
                    PickerDetail {
                        category: "Color",
                        caption: format!("{pin}{:.0}% opacity", rgba[3] * 100.),
                        clipboard: Some(Box::new(ClipboardPreview::color(
                            id,
                            rgba,
                            ColorFormat::ALL.map(|format| color_literal(rgba, format)),
                        ))),
                        ..Default::default()
                    }
                } else if let Some(link) = copy.link_info() {
                    link.detail(id, text, start, caption)
                } else if let Some(actions) = copy.single_actions(text) {
                    PickerDetail {
                        category: if actions.json.contains(&true) {
                            "Original JSON"
                        } else {
                            "Original text"
                        },
                        title: String::new(),
                        body: detail_text(text.get(start..)?, start > 0),
                        caption,
                        clipboard: Some(Box::new(actions)),
                    }
                } else {
                    let link = copy.is_link();
                    let credentials =
                        link && link::authority(text).is_some_and(|a| a.contains('@'));
                    PickerDetail {
                        category: if link { "Link" } else { "Text" },
                        body: if credentials {
                            "Credentials hidden in preview".into()
                        } else {
                            detail_text(text.get(start..)?, start > 0)
                        },
                        caption,
                        ..Default::default()
                    }
                }
            }
            ClipboardEntry::Png { width, height, .. } => PickerDetail {
                category: "PNG image",
                title: match (width, height) {
                    (Some(w), Some(h)) => format!("{w} × {h}"),
                    _ => String::new(),
                },
                caption,
                ..Default::default()
            },
        })
    }

    pub(crate) fn toggle_pin(&mut self, index: usize) -> Result<bool, &'static str> {
        let copy = self.entries.get(index).ok_or("Copy no longer available")?;
        if !copy.pinned {
            let mut count = 1;
            let mut bytes = copy.payload.payload_bytes();
            for pinned in self.entries.iter().filter(|item| item.pinned) {
                count += 1;
                bytes += pinned.payload.payload_bytes();
            }
            if count >= MAX_ENTRIES
                || bytes + MAX_IMAGE_HISTORY_BYTES.max(MAX_TEXT_BYTES) > MAX_HISTORY_BYTES
            {
                return Err("Unpin another item to leave room for new copies");
            }
        }
        let pinned = !copy.pinned;
        self.entries[index].pinned = pinned;
        Ok(pinned)
    }

    /// Drop one entry, returning whether it existed.
    pub fn remove(&mut self, index: usize) -> bool {
        self.entries.remove(index).is_some()
    }

    /// Drop everything, returning how many entries were removed.
    pub fn clear(&mut self) -> usize {
        let count = self.entries.len();
        self.entries.clear();
        count
    }

    pub(super) fn pinned_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.pinned).count()
    }

    fn clear_unpinned(&mut self) -> usize {
        let before = self.len();
        self.entries.retain(|entry| entry.pinned);
        before - self.len()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Bounded display copy with line structure retained and directional controls removed.
fn detail_text(text: &str, clipped: bool) -> String {
    const LIMIT: usize = 512;
    let mut input = text.chars();
    let clean = input.by_ref().take(LIMIT * 2).filter_map(|ch| match ch {
        '\n' => Some(ch),
        '\t' => Some(' '),
        ch if directional_control(ch) || ch.is_control() => None,
        ch => Some(ch),
    });
    let mut chars = clipped.then_some('…').into_iter().chain(clean);
    let mut output: String = chars.by_ref().take(LIMIT).collect();
    if output.chars().count() == LIMIT || input.next().is_some() {
        pop_grapheme(&mut output);
        output.push('…');
    }
    output
}

/// The text renderer needs one line without embedded NULs or control codes.
/// Keep the original payload untouched for re-offer and deduplication.
fn preview_separator(ch: char) -> bool {
    ch.is_whitespace() || ch.is_control() || directional_control(ch)
}

/// One line, whitespace collapsed, ellipsized — clipboard text is routinely
/// multi-line and the list rows do not wrap.
#[must_use]
pub fn preview(text: &str) -> String {
    preview_chars(text.chars())
}

fn preview_chars(chars: impl IntoIterator<Item = char>) -> String {
    let mut out = String::with_capacity(MAX_PREVIEW_CHARS);
    let mut output_chars = 0;
    let mut pending_space = false;

    for ch in chars {
        if preview_separator(ch) {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            if push_preview_char(&mut out, &mut output_chars, ' ') {
                return out;
            }
            pending_space = false;
        }
        if push_preview_char(&mut out, &mut output_chars, ch) {
            return out;
        }
    }
    out
}

/// Append one collapsed character. The first character beyond the visible
/// limit proves truncation is needed, so replace the last visible character
/// with an ellipsis and let the caller stop consuming the source immediately.
fn push_preview_char(out: &mut String, output_chars: &mut usize, ch: char) -> bool {
    if *output_chars == MAX_PREVIEW_CHARS {
        pop_grapheme(out);
        out.push('\u{2026}');
        return true;
    }
    out.push(ch);
    *output_chars += 1;
    false
}

/// Compact byte size for PNG picker labels (`1.2M`, `512K`, `42B`).
#[must_use]
pub fn format_byte_size(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if (bytes as f64) < MIB {
        let kib = bytes as f64 / KIB;
        if kib < 10.0 {
            format!("{kib:.1}K")
        } else {
            format!("{kib:.0}K")
        }
    } else {
        format!("{:.1}M", bytes as f64 / MIB)
    }
}

/// Human label for a PNG history entry (also the IPC preview).
#[must_use]
pub fn png_preview_label(bytes: usize, width: Option<u32>, height: Option<u32>) -> String {
    let size = format_byte_size(bytes);
    match (width, height) {
        (Some(w), Some(h)) => format!("PNG {w}\u{00d7}{h}  {size}"),
        _ => format!("PNG \u{00b7} {size}"),
    }
}

/// Read width/height from a PNG IHDR when the leading bytes look valid.
#[must_use]
pub fn png_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    // Require the complete IHDR chunk: signature(8), framing(8), data(13), CRC(4).
    const IHDR_PREFIX: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    if bytes.len() < 33 || !bytes.starts_with(IHDR_PREFIX) {
        return (None, None);
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return (None, None);
    }
    (Some(width), Some(height))
}

/// Compact labels keep the single-string picker API stable. The panel has
/// its own trailing column with room for the full unit.
fn text_shape(text: &str, search: &SearchFacts, compact: bool) -> String {
    let lines = search.line_count(text);
    if lines > 1 {
        return if compact {
            format!("{lines}L")
        } else {
            format!("{lines} lines")
        };
    }
    let count = search.char_count(text);
    if compact {
        format!("{count}c")
    } else if count == 1 {
        "1 char".into()
    } else {
        format!("{count} chars")
    }
}

/// One picker row: position, a hint of how much was copied, and the preview.
///
/// PNG rows lead with FontAwesome-4 `file-image-o`; when a thumbnail texture
/// has uploaded the compositor strips that glyph (see
/// `compositor_common::row_icons::CLIPBOARD_PNG_GLYPH`) so the icon and the
/// glyph never show side by side.
#[must_use]
pub fn picker_row(entry: &ClipboardEntry, index: usize) -> String {
    match entry {
        ClipboardEntry::Text { text, .. } => format!(
            "\u{f0ea} {:>2}  {:<6} {}",
            index + 1,
            text_shape(text, &SearchFacts::default(), true),
            preview(text)
        ),
        ClipboardEntry::Png {
            bytes,
            width,
            height,
            ..
        } => format!(
            "\u{f1c5} {:>2}  {}",
            index + 1,
            png_preview_label(bytes.len(), *width, *height)
        ),
    }
}

/// The trailing column contains only facts derived from the entry, never
/// text taken from the preview. A copy can contain arbitrary separators.
pub(super) struct ClipboardRow {
    /// Byte offset near a search hit. Reuse the original scan on selection.
    pub(super) detail_start: usize,
    pub(super) text: String,
    pub(super) details: String,
    pub(super) icon: Option<String>,
}

/// Parse a standalone CSS/design color literal (`#RGB`, `#RGBA`, `#RRGGBB`,
/// `#RRGGBBAA` or comma-separated RGB(A) / HSL(A)) for live Clipboard
/// previews. The generated function forms can be copied again.
#[must_use]
pub fn parse_color_literal(text: &str) -> Option<[f32; 4]> {
    let (rgb, alpha) = parse_color_components(text)?;
    Some([rgb[0], rgb[1], rgb[2], alpha as f32])
}

/// Keep the original alpha precision until compositing onto a known
/// background. The general-purpose UI preview uses f32 for all channels.
pub(super) fn parse_color_components(text: &str) -> Option<([f32; 3], f64)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        let nibble = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let bytes = hex.as_bytes();
        let (r, g, b, a) = match bytes.len() {
            3 => {
                let r = nibble(bytes[0])?;
                let g = nibble(bytes[1])?;
                let b = nibble(bytes[2])?;
                ((r << 4) | r, (g << 4) | g, (b << 4) | b, 255)
            }
            4 => {
                let r = nibble(bytes[0])?;
                let g = nibble(bytes[1])?;
                let b = nibble(bytes[2])?;
                let a = nibble(bytes[3])?;
                ((r << 4) | r, (g << 4) | g, (b << 4) | b, (a << 4) | a)
            }
            6 => (
                (nibble(bytes[0])? << 4) | nibble(bytes[1])?,
                (nibble(bytes[2])? << 4) | nibble(bytes[3])?,
                (nibble(bytes[4])? << 4) | nibble(bytes[5])?,
                255,
            ),
            8 => (
                (nibble(bytes[0])? << 4) | nibble(bytes[1])?,
                (nibble(bytes[2])? << 4) | nibble(bytes[3])?,
                (nibble(bytes[4])? << 4) | nibble(bytes[5])?,
                (nibble(bytes[6])? << 4) | nibble(bytes[7])?,
            ),
            _ => return None,
        };
        return Some(([r, g, b].map(|v| f32::from(v) / 255.), f64::from(a) / 255.));
    }

    let lower = trimmed.to_ascii_lowercase();
    let (function, args) = lower.split_once('(')?;
    let has_alpha = match function {
        "rgba" | "hsla" => true,
        "rgb" | "hsl" => false,
        _ => return None,
    };
    let parts: Vec<&str> = args.strip_suffix(')')?.split(',').map(str::trim).collect();
    if parts.len() != 3 + usize::from(has_alpha) {
        return None;
    }
    let a = if has_alpha {
        let raw = parts[3].parse::<f64>().ok()?;
        if !raw.is_finite() || !(0.0..=1.0).contains(&raw) {
            return None;
        }
        raw
    } else {
        1.0
    };
    let [r, g, b] = if matches!(function, "hsl" | "hsla") {
        let hue = parts[0].parse::<f32>().ok()?;
        if !hue.is_finite() {
            return None;
        }
        let percent = |text: &str| {
            let value = text.strip_suffix('%')?.parse::<f32>().ok()?;
            (0.0..=100.).contains(&value).then_some(value / 100.)
        };
        super::wallpaper_colors::hsl_to_rgb([hue, percent(parts[1])?, percent(parts[2])?])
    } else {
        let channel = |text: &str| text.parse::<u8>().ok().map(|v| f32::from(v) / 255.);
        [channel(parts[0])?, channel(parts[1])?, channel(parts[2])?]
    };
    Some(([r, g, b], a))
}

/// Only HEX quantizes alpha to a byte. The function forms keep the
/// original precision, including fully transparent colors.
pub(super) fn color_literal([r, g, b, a]: [f32; 4], format: ColorFormat) -> String {
    let [red, green, blue, alpha] = [r, g, b, a].map(|v| (v * 255.).round() as u8);
    let opaque = a == 1.;
    // Keep even a subnormal input within the 64-byte literal budget.
    let opacity = || {
        if a > 0. && a < 0.000001 {
            format!("{a:e}")
        } else {
            a.to_string()
        }
    };
    match format {
        ColorFormat::Hex if opaque => format!("#{red:02X}{green:02X}{blue:02X}"),
        ColorFormat::Hex => format!("#{red:02X}{green:02X}{blue:02X}{alpha:02X}"),
        ColorFormat::Rgb if opaque => format!("rgb({red}, {green}, {blue})"),
        ColorFormat::Rgb => format!("rgba({red}, {green}, {blue}, {})", opacity()),
        ColorFormat::Hsl => {
            let [h, s, l] = super::wallpaper_colors::rgb_to_hsl([r, g, b]);
            let [h, s, l] = [h, s * 100., l * 100.].map(|v| (v * 100.).round() / 100.);
            if opaque {
                format!("hsl({h}, {s}%, {l}%)")
            } else {
                format!("hsla({h}, {s}%, {l}%, {})", opacity())
            }
        }
    }
}

/// Re-evaluate the action against the original payload at activation. A
/// truncated label or preview is never sent to the system clipboard.
pub(super) fn variant(text: &str, action: ClipboardAction) -> Option<String> {
    match action {
        ClipboardAction::CopyMarked(_)
        | ClipboardAction::SetSeparator(_)
        | ClipboardAction::MoveMarked(..) => None,
        ClipboardAction::Color(format) => Some(color_literal(parse_color_literal(text)?, format)),
        ClipboardAction::CleanLink | ClipboardAction::Host => link::Link::copy(text, action),
        ClipboardAction::FormatJson | ClipboardAction::CompactJson => json::copy(text, action),
        ClipboardAction::JoinLines | ClipboardAction::Dedent | ClipboardAction::UniqueLines => {
            multiline::Multiline::parse(text)?.copy(action)
        }
    }
}

/// Plain content matching. Text matches a case-insensitive substring of
/// the full payload; PNG matches a synthetic haystack (`png`, `image`, and
/// dimension tokens). An empty query matches everything.
#[must_use]
pub fn matches_query(entry: &ClipboardEntry, query: &str) -> bool {
    let needle = normalize_query(query);
    matches_normalized_query(entry, &needle)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum JsonKind {
    Array,
    Object,
}

impl JsonKind {
    fn parse(text: &str) -> Option<Self> {
        let kind = match text.trim_ascii().as_bytes() {
            [b'[', .., b']'] => Self::Array,
            [b'{', .., b'}'] => Self::Object,
            _ => return None,
        };
        // Validate the entire original, including JSON's whitespace rules.
        // Skipping values avoids allocating decoded strings or a value tree.
        serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
        Some(kind)
    }
}

// Check cheap metadata before fields that can inspect the entire payload.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ClipboardField {
    Invalid,
    Pinned(bool),
    Image(bool),
    Marked(bool),
    Age(Comparison),
    Measure(Metric, Comparison),
    Color,
    Link,
    Host(link::HostFilter),
    Cleanable,
    Multiline,
    Json(Option<JsonKind>),
    Duplicates,
    Text(String, Option<String>),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ClipboardCondition {
    field: ClipboardField,
    excluded: bool,
}

impl ClipboardCondition {
    fn parse(word: &str) -> Option<Self> {
        use ClipboardField::{Color, Image, Link, Multiline, Pinned};
        // Only recognized fields are operators. A leading dash on ordinary
        // text, an unknown field or a second dash stays in the phrase.
        let stripped = word.strip_prefix(['-', '－']);
        let field = match stripped.unwrap_or(word).split_once([':', '：'])? {
            ("text" | "文本", "") => ClipboardField::Invalid,
            ("text" | "文本", value) => {
                ClipboardField::Text(value.to_owned(), decomposed_phrase(value))
            }
            ("is" | "状态", "pinned" | "置顶") => Pinned(true),
            ("is" | "状态", "unpinned" | "未置顶") => Pinned(false),
            ("is" | "状态", "marked" | "已标记") => ClipboardField::Marked(true),
            ("is" | "状态", "unmarked" | "未标记") => ClipboardField::Marked(false),
            ("is" | "状态", "json" | "ｊｓｏｎ") => ClipboardField::Json(None),
            ("is" | "状态", "array" | "数组") => ClipboardField::Json(Some(JsonKind::Array)),
            ("is" | "状态", "object" | "对象") => ClipboardField::Json(Some(JsonKind::Object)),
            ("is" | "状态", "duplicates" | "重复行") => ClipboardField::Duplicates,
            ("is" | "状态", "cleanable" | "可清理") => ClipboardField::Cleanable,
            // A partial state filter must not arm an unrelated row, even
            // when excluded. Unknown fields still belong to the phrase.
            ("is" | "状态", state)
                if [
                    "marked",
                    "unmarked",
                    "已标记",
                    "未标记",
                    "json",
                    "ｊｓｏｎ",
                    "array",
                    "数组",
                    "object",
                    "对象",
                    "duplicates",
                    "重复行",
                    "cleanable",
                    "可清理",
                ]
                .iter()
                .any(|label| label.starts_with(state)) =>
            {
                ClipboardField::Invalid
            }
            ("age" | "距今" | "时间", value) => {
                Comparison::age(value).map_or(ClipboardField::Invalid, ClipboardField::Age)
            }
            ("type" | "类型", "image" | "图片") => Image(true),
            ("type" | "类型", "text" | "文本") => Image(false),
            ("type" | "类型", "color" | "颜色") => Color,
            ("type" | "类型", "link" | "链接") => Link,
            (name @ ("host" | "主机" | "domain" | "域名"), value) => {
                link::HostFilter::parse(value, matches!(name, "domain" | "域名"))
                    .map_or(ClipboardField::Invalid, ClipboardField::Host)
            }
            ("is" | "状态", "multiline" | "多行") => Multiline,
            (name, value) => {
                let metric = Metric::parse(name)?;
                match metric.comparison(value) {
                    Some(test) => ClipboardField::Measure(metric, test),
                    None => ClipboardField::Invalid,
                }
            }
        };
        Some(Self {
            field,
            excluded: stripped.is_some(),
        })
    }

    fn matches(
        &self,
        copy: &StoredCopy,
        index: usize,
        marks: Option<&ClipboardSelection>,
        age: Option<u64>,
    ) -> bool {
        let found = match self.field {
            // An unfinished exclusion must not select every copy.
            ClipboardField::Invalid => return false,
            ClipboardField::Pinned(value) => value == copy.pinned,
            ClipboardField::Image(value) => {
                value == matches!(copy.payload, ClipboardEntry::Png { .. })
            }
            ClipboardField::Marked(value) => {
                value == marks.is_some_and(|selection| selection.number(copy.id).is_some())
            }
            ClipboardField::Age(test) => {
                let Some(seconds) = age else { return false };
                test.matches(seconds)
            }
            ClipboardField::Measure(metric, test) => metric
                .value(copy, index)
                .is_some_and(|value| test.matches(value as u64)),
            ClipboardField::Color => {
                matches!(&copy.payload, ClipboardEntry::Text { text, .. } if parse_color_literal(text).is_some())
            }
            ClipboardField::Link => copy.is_link(),
            ClipboardField::Host(ref filter) => {
                copy.link_info().is_some_and(|link| filter.matches(link))
            }
            ClipboardField::Cleanable => copy.link_info().is_some_and(link::Link::cleanable),
            ClipboardField::Multiline => copy.is_multiline(),
            ClipboardField::Json(expected) => match &copy.payload {
                ClipboardEntry::Text { text, .. } => copy
                    .search
                    .json
                    .get_or_init(|| JsonKind::parse(text))
                    .is_some_and(|kind| expected.is_none_or(|wanted| kind == wanted)),
                ClipboardEntry::Png { .. } => false,
            },
            ClipboardField::Duplicates => copy.text_actions().is_some_and(|preview| {
                matches!(preview.actions[2], Some((ClipboardAction::UniqueLines, _)))
            }),
            ClipboardField::Text(..) => unreachable!("text conditions share one row search"),
        };
        found != self.excluded
    }
}

// A local shape check only. Never open, resolve or fetch copied content.
fn web_link(text: &str) -> bool {
    let text = text.trim();
    ["https://", "http://"].into_iter().any(|prefix| {
        let Some((scheme, rest)) = text.split_at_checked(prefix.len()) else {
            return false;
        };
        scheme.eq_ignore_ascii_case(prefix)
            && !rest.is_empty()
            && !rest.starts_with(['/', '?', '#'])
            && !rest.contains(preview_separator)
    })
}

/// Parse once per edit. A metadata mismatch skips both the full-text scan
/// and any thumbnail work. Unknown fields remain part of the original phrase.
pub(super) struct ClipboardQuery {
    pub(super) age_snapshot_ms: Option<u64>,
    fields: Vec<ClipboardCondition>,
    phrase: String,
    decomposed: Option<String>,
}

impl ClipboardQuery {
    /// Read just the optional leading field. The query remains the only
    /// state, so edits, pasted fields and both input paths always agree.
    pub(super) fn scope(query: &str) -> Option<(ClipboardScope, &str)> {
        use ClipboardField::{Color, Image, Link, Multiline, Pinned};
        if !query.contains([':', '：']) {
            return Some((ClipboardScope::All, query));
        }
        let (first, rest) = query.split_once(preview_separator).unwrap_or((query, ""));
        let leading = ClipboardCondition::parse(&first.to_lowercase());
        if leading.as_ref().is_some_and(|condition| condition.excluded) {
            return None;
        }
        let (scope, phrase) = match leading.map(|condition| condition.field) {
            None => (ClipboardScope::All, query),
            Some(Pinned(true)) => (ClipboardScope::Pinned, rest),
            Some(Pinned(false)) => (ClipboardScope::Unpinned, rest),
            Some(Image(true)) => (ClipboardScope::Images, rest),
            Some(Image(false)) => (ClipboardScope::Text, rest),
            Some(Color) => (ClipboardScope::Colors, rest),
            Some(Link) => (ClipboardScope::Links, rest),
            Some(Multiline) => (ClipboardScope::Multiline, rest),
            Some(
                ClipboardField::Marked(_)
                | ClipboardField::Age(_)
                | ClipboardField::Measure(..)
                | ClipboardField::Duplicates
                | ClipboardField::Json(_)
                | ClipboardField::Host(_)
                | ClipboardField::Cleanable
                | ClipboardField::Text(..)
                | ClipboardField::Invalid,
            ) => return None,
        };
        // Never reinterpret a literal search or silently change a custom
        // combination of fields. Only the leading field is a cycling slot.
        if matches!(
            normalize_query(phrase).split_once([':', '：']),
            Some(("literal" | "原文", _))
        ) || !Self::parse(phrase).fields.is_empty()
        {
            return None;
        }
        Some((scope, phrase))
    }

    pub(super) fn with_scope(
        query: &str,
        select: impl FnOnce(ClipboardScope) -> ClipboardScope,
    ) -> Result<String, &'static str> {
        let (current, phrase) = Self::scope(query).ok_or("Custom search · Ctrl+U to clear")?;
        let target = select(current);
        if current == target {
            // Preserve the spelling and separator of a hand-typed field.
            return Ok(query.to_owned());
        }
        let prefix = match target {
            ClipboardScope::All => "",
            ClipboardScope::Pinned => "is:pinned ",
            ClipboardScope::Links => "type:link ",
            ClipboardScope::Images => "type:image ",
            ClipboardScope::Multiline => "is:multiline ",
            ClipboardScope::Colors => "type:color ",
            ClipboardScope::Text => "type:text ",
            ClipboardScope::Unpinned => "is:unpinned ",
        };
        Ok(format!("{prefix}{phrase}"))
    }

    pub(super) fn parse(query: &str) -> Self {
        Self::parse_at(query, None)
    }

    pub(super) fn parse_at(query: &str, snapshot: Option<u64>) -> Self {
        let phrase = normalize_query(query);
        let mut fields = Vec::new();
        if let Some(("literal" | "原文", value)) = phrase.split_once([':', '：']) {
            return Self::from_parts(fields, value.to_owned());
        }
        if !phrase.contains([':', '：']) {
            return Self::from_parts(fields, phrase);
        }
        // Splitting the normalized string on a single space also keeps
        // leading and trailing separators on the user's search phrase.
        let mut words = Vec::new();
        for word in phrase.split(' ') {
            if let Some(condition) = ClipboardCondition::parse(word) {
                fields.push(condition);
            } else {
                words.push(word);
            }
        }
        // Repeating a field, including in another language, must not
        // multiply scans of large copies.
        fields.sort_unstable_by(|left, right| match (&left.field, &right.field) {
            (ClipboardField::Text(a, _), ClipboardField::Text(b, _)) => {
                b.len().cmp(&a.len()).then_with(|| left.cmp(right))
            }
            _ => left.cmp(right),
        });
        fields.dedup();
        let mut filter = Self::from_parts(fields, words.join(" "));
        if filter
            .fields
            .iter()
            .any(|term| matches!(term.field, ClipboardField::Age(_)))
        {
            filter.age_snapshot_ms = Some(snapshot.unwrap_or_else(now_unix_ms));
        }
        filter
    }

    fn from_parts(fields: Vec<ClipboardCondition>, phrase: String) -> Self {
        let decomposed = decomposed_phrase(&phrase);
        Self {
            age_snapshot_ms: None,
            fields,
            phrase,
            decomposed,
        }
    }

    pub(super) fn uses_marks(&self) -> bool {
        self.fields
            .iter()
            .any(|condition| matches!(condition.field, ClipboardField::Marked(_)))
    }

    fn picker_row(
        &self,
        copy: &StoredCopy,
        index: usize,
        marks: Option<&ClipboardSelection>,
    ) -> Option<ClipboardRow> {
        let entry = &copy.payload;
        let pinned = copy.pinned;
        let age = self
            .age_snapshot_ms
            .and_then(|now| age_seconds(now, entry.captured_unix_ms()));
        let search = match entry {
            ClipboardEntry::Text { text, .. } => Some(SearchText::new(&copy.search, text)),
            ClipboardEntry::Png { .. } => None,
        };
        let mut text_hit = None;
        for condition in &self.fields {
            if let ClipboardField::Text(needle, decomposed) = &condition.field {
                let hit = search
                    .as_ref()
                    .and_then(|search| search.find(needle, decomposed.as_deref()));
                if hit.is_some() == condition.excluded {
                    return None;
                }
                if !condition.excluded && text_hit.is_none() {
                    text_hit = hit.map(|at| (at, needle.as_str()));
                }
            } else if !condition.matches(copy, index, marks, age) {
                return None;
            }
        }
        let mut detail_start = 0;
        let excerpt = match entry {
            _ if self.phrase.is_empty() && text_hit.is_none() => None,
            ClipboardEntry::Text { text, .. } => {
                let (hit, needle) = if self.phrase.is_empty() {
                    text_hit?
                } else {
                    (
                        search
                            .as_ref()?
                            .find(&self.phrase, self.decomposed.as_deref())?,
                        self.phrase.as_str(),
                    )
                };
                // A match can be thousands of lines into a copy. Show its
                // own line with a little preceding context, even on a short card.
                detail_start = excerpt_start(text, hit, 24, true);
                Some(matched_preview(text, hit, needle))
            }
            ClipboardEntry::Png { .. } if matches_normalized_query(entry, &self.phrase) => None,
            _ => return None,
        };
        let text = match entry {
            ClipboardEntry::Text { text, .. } => {
                // Retain the pin even when the trailing column cannot fit.
                let glyph = if pinned {
                    '\u{f08d}'
                } else if copy.is_link() {
                    '\u{f0c1}'
                } else {
                    '\u{f0ea}'
                };
                let label = excerpt.unwrap_or_else(|| preview(text));
                format!("{glyph}  {label}")
            }
            ClipboardEntry::Png { width, height, .. } => {
                // Only the leading image glyph is replaced by a thumbnail.
                let pin = if pinned { "\u{f08d}  " } else { "" };
                let label = match (width, height) {
                    (Some(w), Some(h)) => format!("PNG {w}×{h}"),
                    _ => "PNG".into(),
                };
                format!("\u{f1c5}  {pin}{label}")
            }
        };
        let marker = if pinned { "Pinned  ·  " } else { "" };
        // Filter before hashing a screenshot or building the displayed label.
        let info = copy.row_info();
        let mut details = format!("{marker}{}  ·  {}", index + 1, info.shape);
        if let (Some(now), Some(seconds)) = (self.age_snapshot_ms, age) {
            let label = if seconds < 60 {
                format!("{seconds}s")
            } else {
                super::notifications::format_age(now, entry.captured_unix_ms())
            };
            details.push_str("  ·  ");
            details.push_str(&label);
        }
        Some(ClipboardRow {
            detail_start,
            text,
            details,
            icon: info.icon.clone(),
        })
    }
}

/// Normalize a picker query once before walking the bounded history. The
/// panel rebuild calls the matcher for every entry on every keystroke, so
/// lowercasing inside each call repeated the same Unicode allocation up to
/// [`MAX_ENTRIES`] times.
pub(crate) fn normalize_query(query: &str) -> String {
    collapse_filter_spaces(&lowercase_key(query))
}

fn decomposed_phrase(needle: &str) -> Option<String> {
    if needle.is_ascii() {
        return None;
    }
    match icu_normalizer::DecomposingNormalizerBorrowed::new_nfd().normalize(needle) {
        Cow::Borrowed(_) => None,
        Cow::Owned(nfd) => Some(nfd),
    }
}

/// Search the same phrase the preview shows, including beyond the preview
/// limit. Keep leading and trailing separators so typing a space still
/// narrows the list and "word " does not match "wording".
fn collapse_filter_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if preview_separator(ch) {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// Map a match back to the original text. Case conversion can change the
// byte length of a character or expand it into several characters (İ).
fn source_offset(text: &str, offset: usize, collapsed: bool) -> usize {
    if offset == 0 || (!collapsed && text.get(..offset).is_some_and(str::is_ascii)) {
        return offset;
    }
    let mut normalized = 0;
    let mut after_space = false;
    for (at, ch) in text.char_indices() {
        if collapsed && preview_separator(ch) {
            normalized += usize::from(!after_space);
            after_space = true;
        } else {
            normalized += if ch.is_ascii() {
                1
            } else {
                ch.to_lowercase().map(char::len_utf8).sum::<usize>()
            };
            after_space = false;
        }
        if normalized > offset {
            return at;
        }
    }
    text.len()
}

/// If the start of the context falls inside a grapheme, drop the partial
/// character. If the hit itself lies inside it, include the whole character.
fn excerpt_start(text: &str, hit: usize, context: usize, single_line: bool) -> usize {
    let start = text[..hit]
        .char_indices()
        .rev()
        .take(context)
        .take_while(|(_, ch)| !single_line || *ch != '\n')
        .last()
        .map_or(hit, |(offset, _)| offset);
    let mut cursor = GraphemeCursor::new(start, text.len(), true);
    if cursor.is_boundary(text, 0).unwrap_or(true) {
        return start;
    }
    if let Ok(Some(next)) = cursor.next_boundary(text, 0)
        && next <= hit
    {
        return next;
    }
    GraphemeCursor::new(start, text.len(), true)
        .prev_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(0)
}

// Only the visible picker receives this excerpt. IPC keeps its fixed prefix,
// and copying always uses the unmodified payload. Reuse the same one-line
// sanitizer and character budget as an ordinary preview.
fn matched_preview(text: &str, hit: usize, needle: &str) -> String {
    let initial = preview(text);
    if hit == 0
        || !initial.ends_with('…')
        || normalize_query(initial.trim_end_matches('…')).contains(needle)
    {
        return initial;
    }
    let context = (MAX_PREVIEW_CHARS - 2)
        .saturating_sub(needle.chars().count())
        .min(12);
    let at = excerpt_start(text, hit, context, false);
    if at == 0 {
        return initial;
    }
    preview_chars(std::iter::once('…').chain(text[at..].chars()))
}

// A history full of text can hold 12.5 MiB. Try an exact hit in a
// preview-sized prefix before lowercasing. A byte limit inside a
// multibyte character must not discard the entire prefix.
fn prefix_hit(text: &str, needle: &str) -> Option<usize> {
    let mut end = text.len().min(4 * MAX_PREVIEW_CHARS);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].find(needle)
}

/// Cache small facts about an immutable payload. A full history can hold
/// 12.5 MiB of text. Never retain a folded copy or a previous query.
#[derive(Debug, Default)]
struct SearchFacts {
    json: OnceLock<Option<JsonKind>>,
    json_actions: OnceLock<[bool; 2]>,
    link: OnceLock<Option<link::Link>>,
    lines: OnceLock<usize>,
    chars: OnceLock<usize>,
    words: OnceLock<usize>,
    ascii: OnceLock<bool>,
    already_lower: OnceLock<bool>,
    composed_prefix: OnceLock<usize>,
}

impl SearchFacts {
    fn line_count(&self, text: &str) -> usize {
        *self.lines.get_or_init(|| text.lines().count())
    }

    fn char_count(&self, text: &str) -> usize {
        *self.chars.get_or_init(|| text.chars().count())
    }

    // Count runs separated by Unicode whitespace in the original payload.
    // Only an explicit words: filter needs this scan.
    fn word_count(&self, text: &str) -> usize {
        *self.words.get_or_init(|| text.split_whitespace().count())
    }

    fn find(&self, text: &str, needle: &str, decomposed: Option<&str>) -> Option<usize> {
        SearchText::new(self, text).find(needle, decomposed)
    }
}

/// Lowercase and NFC buffers belong to a single row evaluation. Multiple
/// text conditions reuse them, and no extra payload survives the query.
struct SearchText<'a> {
    facts: &'a SearchFacts,
    text: &'a str,
    lower: OnceCell<Cow<'a, str>>,
    composed: OnceCell<Option<String>>,
}

impl<'a> SearchText<'a> {
    fn new(facts: &'a SearchFacts, text: &'a str) -> Self {
        Self {
            facts,
            text,
            lower: OnceCell::new(),
            composed: OnceCell::new(),
        }
    }

    fn find(&self, needle: &str, decomposed: Option<&str>) -> Option<usize> {
        let text = self.text;
        // A Chinese or accented query cannot match an ASCII-only payload.
        // Do that scan at most once, even for a full history of long logs.
        if !needle.is_ascii() && *self.facts.ascii.get_or_init(|| text.is_ascii()) {
            return None;
        }
        if let Some(at) = prefix_hit(text, needle) {
            return Some(at);
        }
        let lower = self.lower.get_or_init(|| {
            if self.facts.already_lower.get() == Some(&true) {
                Cow::Borrowed(text)
            } else {
                let folded = text.to_lowercase();
                self.facts.already_lower.get_or_init(|| folded == text);
                Cow::Owned(folded)
            }
        });
        let direct = |phrase| {
            let (at, collapsed) = folded_match(lower, phrase)?;
            if !collapsed && matches!(lower, Cow::Borrowed(_)) {
                return Some(at);
            }
            Some(source_offset(text, at, collapsed))
        };
        if let Some(at) = direct(needle) {
            return Some(at);
        }
        if needle.is_ascii() || self.facts.composed_prefix.get() == Some(&lower.len()) {
            return None;
        }
        // A copy in decomposed form is common. Try a short equivalent
        // needle before processing the entire payload for mixed spellings.
        if let Some(nfd) = decomposed
            && let Some(at) = direct(nfd)
        {
            return Some(at);
        }
        // An accent near the end must not force another normalization
        // pass over the entire preceding document on each keystroke.
        let prefix = *self
            .facts
            .composed_prefix
            .get_or_init(|| NFC.split_normalized(lower).0.len());
        if prefix == lower.len() {
            return None;
        }
        let composed = self
            .composed
            .get_or_init(|| {
                let mut composed = String::with_capacity(lower.len());
                composed.push_str(&lower[..prefix]);
                NFC.normalize_to(&lower[prefix..], &mut composed).ok()?;
                Some(composed)
            })
            .as_ref()?;
        let (at, collapsed) = folded_match(composed, needle)?;
        // NFC preserves extended grapheme boundaries even when the
        // number of scalars and bytes changes. Translate only on a hit.
        let hit = if collapsed {
            source_offset(composed, at, true)
        } else {
            at
        };
        if hit < prefix {
            return Some(source_offset(text, hit, false));
        }
        let ((original, _), _) = lower[prefix..]
            .grapheme_indices(true)
            .zip(composed[prefix..].grapheme_indices(true))
            .find(|(_, (i, glyph))| i + glyph.len() > hit - prefix)?;
        Some(source_offset(text, prefix + original, false))
    }
}

fn text_match(text: &str, needle: &str) -> Option<usize> {
    SearchFacts::default().find(text, needle, decomposed_phrase(needle).as_deref())
}

// Returns a byte offset and whether it is measured after collapsing spaces.
fn folded_match(lower: &str, needle: &str) -> Option<(usize, bool)> {
    if let Some(at) = lower.find(needle) {
        return Some((at, false));
    }
    // Only a phrase with a separator can gain a match after collapsing.
    let (first, rest) = needle.split_once(' ')?;
    // Rule out missing fragments before checking the separators.
    if !lower.contains(first) || !lower.contains(rest.rsplit(' ').next().unwrap_or_default()) {
        return None;
    }
    // One boundary is common. Only the rightmost of overlapping occurrences
    // can be followed by a separator ("aa b" in "aaa\nb"), so scan in
    // reverse and avoid building a second full copy.
    if !first.is_empty() && !rest.contains(' ') {
        return lower.rmatch_indices(first).find_map(|(at, _)| {
            let tail = &lower[at + first.len()..];
            let next = tail.trim_start_matches(preview_separator);
            (next.len() < tail.len() && next.starts_with(rest)).then_some((at, false))
        });
    }
    collapse_filter_spaces(lower)
        .find(needle)
        .map(|at| (at, true))
}

#[must_use]
pub(crate) fn matches_normalized_query(entry: &ClipboardEntry, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    match entry {
        ClipboardEntry::Text { text, .. } => text_match(text, needle).is_some(),
        ClipboardEntry::Png {
            bytes,
            width,
            height,
            ..
        } => {
            if "png image".contains(needle) {
                return true;
            }
            // Keep the existing dimension tokens and accept the visible
            // label, including the size and either spelling of the cross.
            if let (Some(w), Some(h)) = (*width, *height)
                && format!("png image {w} {h} {w}x{h} {w}×{h}").contains(needle)
            {
                return true;
            }
            let label = normalize_query(&png_preview_label(bytes.len(), *width, *height));
            let needle = needle.strip_prefix("image ").unwrap_or(needle);
            label.contains(needle)
                || (needle.contains('x') && label.contains(&needle.replace('x', "×")))
        }
    }
}

/// Wall-clock milliseconds, shared with the notification history.
#[must_use]
fn now_unix_ms() -> u64 {
    crate::jwm::features::notifications::now_unix_ms()
}

impl crate::jwm::Jwm {
    /// Record a copy the backend captured. Offers marked secret never reach
    /// this: the backends drop them before reading the payload, so a password
    /// is not copied into the compositor's memory only to be discarded.
    pub(crate) fn record_clipboard(&mut self, text: &str) -> bool {
        self.capture_clipboard(|history, now| history.record(text, now))
    }

    /// Record a PNG the backend captured or that a screenshot published.
    pub(crate) fn record_clipboard_png(&mut self, bytes: &[u8]) -> bool {
        self.capture_clipboard(|history, now| history.record_png(bytes, now))
    }

    fn capture_clipboard(
        &mut self,
        record: impl FnOnce(&mut ClipboardHistory, u64) -> bool,
    ) -> bool {
        if !CONFIG.load().behavior().clipboard_history {
            return false;
        }
        let history = &mut self.features.clipboard;
        let newest = history.get(0).map(ClipboardEntry::captured_unix_ms);
        let changed = record(history, now_unix_ms());
        if changed {
            self.on_clipboard_history_changed();
        } else if newest != history.get(0).map(ClipboardEntry::captured_unix_ms)
            && self.features.system_ui.clipboard_age_snapshot().is_some()
        {
            // Recapturing the newest copy changes only its timestamp. Keep
            // the original IPC deduplication contract for both text and PNG.
            self.refresh_open_clipboard_picker();
        }
        changed
    }

    fn refresh_open_clipboard_picker(&mut self) {
        if self.features.system_ui.is_clipboard_picker() {
            // An external copy invalidates a held clipboard button even if a
            // repaint happens to preserve the highlight and its position.
            if matches!(
                self.features.system_ui_button_down,
                Some(crate::backend::api::SystemUiButton::CopyClipboard(..))
            ) {
                self.features.system_ui_button_down = None;
            }
            self.features
                .system_ui
                .refresh_clipboard(&self.features.clipboard);
            self.mark_system_ui_dirty();
        }
    }

    pub(crate) fn on_clipboard_history_changed(&mut self) {
        self.refresh_open_clipboard_picker();
        self.broadcast_ipc_event(
            "clipboard/changed",
            serde_json::json!({ "count": self.features.clipboard.len() }),
        );
        self.refresh_open_control_center();
    }

    /// Re-offer a PNG through the backend's native owner when available.
    ///
    /// Preference: X11 `clipboard_image_sender`, then Wayland
    /// [`Backend::set_clipboard_png`](crate::backend::api::Backend::set_clipboard_png),
    /// then `wl-copy` as a last-resort platform helper.
    ///
    /// Takes a borrowed slice so history / screenshot callers can keep their
    /// buffer for `record_clipboard_png` without cloning before the offer.
    pub(crate) fn offer_clipboard_png(
        &self,
        backend: &mut dyn crate::backend::api::Backend,
        png: &[u8],
    ) -> bool {
        if let Some(sender) = backend.clipboard_image_sender() {
            return sender.send_png(png.to_vec());
        }
        if backend.set_clipboard_png(png) {
            return true;
        }
        Self::publish_png_bytes_via_wl_copy(png)
    }

    /// Drop the whole history.
    pub(crate) fn clear_clipboard_history(&mut self) -> usize {
        self.clear_clipboard_with_scope(ClipboardClearScope::All)
    }

    pub(crate) fn clear_clipboard_with_scope(&mut self, scope: ClipboardClearScope) -> usize {
        let cleared = match scope {
            ClipboardClearScope::All => self.features.clipboard.clear(),
            ClipboardClearScope::Unpinned => self.features.clipboard.clear_unpinned(),
        };
        if cleared > 0 && self.features.system_ui.is_clipboard_picker() {
            // The old scroll anchor may be among the removed entries.
            self.features.system_ui.resume_keyboard_viewport();
        }
        self.refresh_open_clipboard_picker();
        if cleared > 0 {
            let remaining = self.features.clipboard.len();
            if scope == ClipboardClearScope::Unpinned {
                self.features.system_ui.set_clipboard_message(format!(
                    "Cleared {cleared} unpinned · Kept {remaining} pinned"
                ));
            }
            self.broadcast_ipc_event(
                "clipboard/changed",
                serde_json::json!({ "count": remaining, "cleared": cleared }),
            );
            self.refresh_open_control_center();
        }
        cleared
    }

    /// JSON snapshot for the `get_clipboard` query.
    ///
    /// Previews only: the full text of every copy (and never raw image bytes)
    /// is exactly what a compromised IPC client should not be handed in one
    /// request.
    pub(crate) fn clipboard_json(&self) -> serde_json::Value {
        let items: Vec<serde_json::Value> = self
            .features
            .clipboard
            .entries
            .iter()
            .enumerate()
            .map(|(index, copy)| match &copy.payload {
                ClipboardEntry::Text {
                    text,
                    captured_unix_ms,
                } => serde_json::json!({
                    "index": index,
                    "kind": "text",
                    "pinned": copy.pinned,
                    "preview": preview(text),
                    "chars": copy.search.char_count(text),
                    "captured_unix_ms": captured_unix_ms,
                }),
                ClipboardEntry::Png {
                    bytes,
                    width,
                    height,
                    captured_unix_ms,
                } => {
                    let mut item = serde_json::json!({
                        "index": index,
                        "kind": "png",
                        "pinned": copy.pinned,
                        "preview": png_preview_label(bytes.len(), *width, *height),
                        "bytes": bytes.len(),
                        "captured_unix_ms": captured_unix_ms,
                    });
                    if let Some(width) = width {
                        item["width"] = serde_json::json!(width);
                    }
                    if let Some(height) = height {
                        item["height"] = serde_json::json!(height);
                    }
                    item
                }
            })
            .collect();
        serde_json::json!({
            "enabled": CONFIG.load().behavior().clipboard_history,
            "count": items.len(),
            "capacity": MAX_ENTRIES,
            "entries": items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ClipboardHistory {
        fn picker_rows(&self, query: &str) -> impl Iterator<Item = (usize, u64, ClipboardRow)> {
            self.filtered_rows(ClipboardQuery::parse(query), None)
        }
    }

    impl ClipboardQuery {
        fn matches(&self, entry: &ClipboardEntry, pinned: bool) -> bool {
            self.picker_row(&copy(entry, pinned), 0, None).is_some()
        }
    }

    fn copy(entry: &ClipboardEntry, pinned: bool) -> StoredCopy {
        StoredCopy {
            id: 1,
            pinned,
            payload: entry.clone(),
            row_info: OnceLock::new(),
            link: OnceLock::new(),
            multiline: OnceLock::new(),
            text_actions: OnceLock::new(),
            search: SearchFacts::default(),
        }
    }

    fn text_entry(text: &str) -> ClipboardEntry {
        ClipboardEntry::Text {
            text: text.to_string(),
            captured_unix_ms: 0,
        }
    }

    fn sample_png(width: u32, height: u32, pad: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(33 + pad);
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        // CRC covers the chunk type and its complete IHDR data. This fixture
        // intentionally omits image chunks; these tests only inspect metadata.
        let mut crc = u32::MAX;
        for byte in &bytes[12..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        bytes.extend_from_slice(&(!crc).to_be_bytes());
        bytes.resize(33 + pad, 0);
        bytes
    }

    #[test]
    fn row_metadata_is_lazy_and_follows_the_payload_across_recopies() {
        let mut history = ClipboardHistory::new();
        let png = sample_png(320, 240, 100);
        history.record_png(&png, 1);
        history.record("one\ntwo", 2);
        assert_eq!(history.picker_rows("absent").count(), 0);
        assert!(
            history
                .entries
                .iter()
                .all(|copy| copy.row_info.get().is_none())
        );

        let (_, text_id, text_row) = history.picker_rows("type:text").next().unwrap();
        assert_eq!(text_row.details, "1  ·  2 lines");
        assert!(text_row.icon.is_none());
        assert!(history.entries[1].row_info.get().is_none());
        let (_, image_id, image_row) = history.picker_rows("type:image").next().unwrap();
        let key = crate::backend::compositor_common::row_icons::memory_icon_key(&png);
        assert_eq!(image_row.icon.as_ref(), Some(&key));
        let original_key = history.entries[1]
            .row_info()
            .icon
            .as_ref()
            .unwrap()
            .as_ptr();

        assert!(history.toggle_pin(0).unwrap());
        assert!(history.record_png(&png, 3));
        let mut rows = history.picker_rows("");
        let (index, id, text_row) = rows.next().unwrap();
        assert_eq!((index, id), (1, text_id));
        assert_eq!(text_row.details, "Pinned  ·  2  ·  2 lines");
        let (index, id, image_row) = rows.next().unwrap();
        assert_eq!((index, id), (0, image_id));
        assert_eq!(image_row.icon, Some(key));
        assert_eq!(
            history.entries[0]
                .row_info()
                .icon
                .as_ref()
                .unwrap()
                .as_ptr(),
            original_key
        );
    }

    #[test]
    fn pin_survives_recopies_and_evicts_the_oldest_unpinned_copy() {
        let mut history = ClipboardHistory::new();
        for i in 0..MAX_ENTRIES {
            assert!(history.record(&format!("item {i}"), 1));
        }
        assert!(history.toggle_pin(MAX_ENTRIES - 1).unwrap());
        let (_, pinned) = history.picker_entries().next().unwrap();
        let id = pinned.id;
        assert!(history.record("incoming", 1));
        assert_eq!(history.len(), MAX_ENTRIES);
        assert!(
            history
                .entries()
                .all(|e| !matches!(e, ClipboardEntry::Text { text, .. } if text == "item 1"))
        );
        assert!(history.record("item 0", 2));
        let (position, after) = history.picker_entries().next().unwrap();
        assert_eq!((position, after.id, after.pinned), (0, id, true));
        assert!(!history.toggle_pin(0).unwrap());
        for index in 0..MAX_ENTRIES - 1 {
            assert!(history.toggle_pin(index).unwrap());
        }
        assert!(history.toggle_pin(MAX_ENTRIES - 1).is_err());
        assert!(history.record("room for new copies", 3));
        assert_eq!(history.clear(), MAX_ENTRIES);
        assert!(history.record("item 0", 1));
        assert!(!history.entries[0].pinned);
        assert_ne!(history.entries[0].id, id);
    }

    #[test]
    fn clearing_unpinned_preserves_text_and_image_identity_order_and_payloads() {
        let mut history = ClipboardHistory::new();
        let png = sample_png(100, 90, 10);
        history.record("old unpinned", 1);
        history.record_png(&png, 2);
        history.toggle_pin(0).unwrap();
        history.record("middle unpinned", 3);
        history.record("keep", 4);
        history.toggle_pin(0).unwrap();
        history.record("new unpinned", 5);
        let ids: Vec<_> = history
            .entries
            .iter()
            .filter(|e| e.pinned)
            .map(|e| e.id)
            .collect();
        assert_eq!(history.clear_unpinned(), 3);
        assert_eq!(history.len(), 2);
        assert_eq!(history.pinned_count(), 2);
        assert!(history.entries.iter().map(|e| e.id).eq(ids));
        assert!(
            matches!(history.get(0), Some(ClipboardEntry::Text { text, .. }) if text == "keep")
        );
        assert!(matches!(history.get(1), Some(ClipboardEntry::Png { bytes, .. }) if bytes == &png));
        assert_eq!(history.clear_unpinned(), 0);
        assert_eq!(history.clear(), 2);
    }

    #[test]
    fn image_pins_leave_room_for_one_maximum_size_copy() {
        let mut history = ClipboardHistory::new();
        let count = MAX_HISTORY_BYTES / MAX_IMAGE_HISTORY_BYTES;
        for i in 0..count {
            assert!(history.record_png(
                &sample_png(i as u32 + 1, 1, MAX_IMAGE_HISTORY_BYTES - 33),
                i as u64
            ));
            assert_eq!(history.toggle_pin(0).is_ok(), i + 1 < count);
        }
        assert!(history.record_png(&sample_png(90, 1, MAX_IMAGE_HISTORY_BYTES - 33), 99));
        assert_eq!(history.len(), count);
        assert_eq!(
            history
                .entries()
                .map(ClipboardEntry::payload_bytes)
                .sum::<usize>(),
            MAX_HISTORY_BYTES
        );
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 99);
        assert!(history.entries.iter().skip(1).all(|copy| copy.pinned));
    }

    #[test]
    fn screenshot_history_evicts_oldest_at_total_byte_budget() {
        let mut history = ClipboardHistory::new();
        let count = 32 * 1024 * 1024 / MAX_IMAGE_HISTORY_BYTES;
        for index in 0..count {
            let png = sample_png(index as u32 + 1, 1, MAX_IMAGE_HISTORY_BYTES - 33);
            assert!(history.record_png(&png, index as u64));
        }
        assert_eq!(history.len(), count);
        // Recopying an old image promotes it without consuming budget twice.
        let first = sample_png(1, 1, MAX_IMAGE_HISTORY_BYTES - 33);
        assert!(history.record_png(&first, 100));
        assert_eq!(history.len(), count);
        // Even one text byte above the exact budget evicts the least recent image.
        assert!(history.record("x", 101));
        let retained: usize = history
            .entries()
            .map(|entry| match entry {
                ClipboardEntry::Text { text, .. } => text.len(),
                ClipboardEntry::Png { bytes, .. } => bytes.len(),
            })
            .sum();
        assert!(retained <= 32 * 1024 * 1024, "retained {retained} bytes");
        assert_eq!(history.len(), count);
        assert_eq!(history.get(1).unwrap().captured_unix_ms(), 100);
        assert!(!history.entries().any(|entry| entry.captured_unix_ms() == 1));
    }

    #[test]
    fn image_insertion_evicts_multiple_old_texts_until_it_fits() {
        let mut history = ClipboardHistory::new();
        for index in 0..16 {
            let text = format!("{index:02}{}", "x".repeat(MAX_TEXT_BYTES - 2));
            assert!(history.record(&text, index));
        }
        for index in 0..7 {
            assert!(history.record_png(
                &sample_png(index + 1, 1, MAX_IMAGE_HISTORY_BYTES - 33),
                100 + index as u64,
            ));
        }
        assert_eq!(history.len(), 23);
        assert!(history.record_png(&sample_png(8, 1, MAX_IMAGE_HISTORY_BYTES - 33), 200));
        assert_eq!(history.len(), 8);
        assert!(
            history
                .entries()
                .all(|entry| matches!(entry, ClipboardEntry::Png { .. }))
        );
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 200);
        assert_eq!(history.get(7).unwrap().captured_unix_ms(), 100);
    }

    #[test]
    fn mixed_history_reclaims_budget_after_remove_and_clear() {
        let mut history = ClipboardHistory::new();
        for index in 0..8 {
            assert!(history.record_png(
                &sample_png(index + 1, 1, MAX_IMAGE_HISTORY_BYTES - 33),
                index as u64
            ));
        }
        assert!(history.remove(3));
        assert!(!history.remove(99));
        let text = "界".repeat(MAX_TEXT_BYTES / 3);
        assert!(history.record(&text, 20));
        assert!(!history.record(&text, 21));
        assert_eq!(history.len(), 8);
        // Three copies of the same UTF-8 payload are still one entry.
        assert!(history.record("separator", 22));
        assert!(history.record(&text, 23));
        assert_eq!(history.len(), 9);
        assert_eq!(history.clear(), 9);
        for index in 0..8 {
            assert!(history.record_png(
                &sample_png(index + 1, 1, MAX_IMAGE_HISTORY_BYTES - 33),
                index as u64
            ));
        }
        assert_eq!(history.len(), 8, "clearing restores the entire byte budget");
        assert!(!history.record_png(&vec![0; MAX_IMAGE_HISTORY_BYTES + 1], 40));
        assert_eq!(history.len(), 8, "rejected payloads must not evict history");
    }

    #[test]
    fn copies_are_recorded_newest_first() {
        let mut history = ClipboardHistory::new();
        assert!(history.record("first", 1_000));
        assert!(history.record("second", 2_000));

        let texts: Vec<&str> = history
            .entries()
            .map(|e| match e {
                ClipboardEntry::Text { text, .. } => text.as_str(),
                ClipboardEntry::Png { .. } => panic!("expected text"),
            })
            .collect();
        assert_eq!(texts, ["second", "first"]);
    }

    #[test]
    fn recopying_moves_an_entry_back_to_the_top() {
        let mut history = ClipboardHistory::new();
        history.record("a", 1_000);
        history.record("b", 2_000);
        history.record("c", 3_000);

        assert!(history.record("a", 4_000));
        let texts: Vec<&str> = history
            .entries()
            .map(|e| match e {
                ClipboardEntry::Text { text, .. } => text.as_str(),
                ClipboardEntry::Png { .. } => panic!("expected text"),
            })
            .collect();
        assert_eq!(texts, ["a", "c", "b"], "no duplicate, just reordered");
        assert_eq!(history.len(), 3);
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 4_000);
    }

    #[test]
    fn recopying_the_newest_entry_changes_nothing() {
        let mut history = ClipboardHistory::new();
        history.record("a", 1_000);
        // The same text copied twice in a row is the common case; it must not
        // report a change and churn the panel.
        assert!(!history.record("a", 2_000));
        assert_eq!(history.len(), 1);
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 2_000);
    }

    #[test]
    fn empty_and_whitespace_copies_are_ignored() {
        let mut history = ClipboardHistory::new();
        assert!(!history.record("", 1_000));
        assert!(!history.record("   \n\t ", 1_000));
        assert!(history.is_empty());
    }

    #[test]
    fn oversized_payloads_are_ignored() {
        let mut history = ClipboardHistory::new();
        let huge = "x".repeat(MAX_TEXT_BYTES + 1);
        assert!(!history.record(&huge, 1_000));
        assert!(history.is_empty());

        // Exactly at the limit is still fine.
        assert!(history.record(&"y".repeat(MAX_TEXT_BYTES), 1_000));
    }

    #[test]
    fn the_history_is_bounded() {
        let mut history = ClipboardHistory::new();
        for index in 0..(MAX_ENTRIES + 10) {
            history.record(&format!("entry {index}"), index as u64);
        }
        assert_eq!(history.len(), MAX_ENTRIES);
        assert_eq!(
            match history.get(0).unwrap() {
                ClipboardEntry::Text { text, .. } => text.as_str(),
                ClipboardEntry::Png { .. } => panic!("expected text"),
            },
            format!("entry {}", MAX_ENTRIES + 9)
        );
    }

    #[test]
    fn png_copies_share_the_newest_first_list_with_text() {
        let mut history = ClipboardHistory::new();
        assert!(history.record("note", 1_000));
        let png = sample_png(1920, 1080, 8);
        assert!(history.record_png(&png, 2_000));
        assert!(history.record("later", 3_000));

        let kinds: Vec<&str> = history
            .entries()
            .map(|entry| match entry {
                ClipboardEntry::Text { .. } => "text",
                ClipboardEntry::Png { .. } => "png",
            })
            .collect();
        assert_eq!(kinds, ["text", "png", "text"]);
    }

    #[test]
    fn identical_pngs_are_reordered_not_duplicated() {
        let mut history = ClipboardHistory::new();
        let png = sample_png(64, 48, 4);
        assert!(history.record_png(&png, 1_000));
        history.record("interrupt", 2_000);
        assert!(history.record_png(&png, 3_000));
        assert_eq!(history.len(), 2);
        assert!(matches!(history.get(0), Some(ClipboardEntry::Png { .. })));
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 3_000);
        // Same bytes already newest: timestamp updates, no churn flag.
        assert!(!history.record_png(&png, 4_000));
        assert_eq!(history.get(0).unwrap().captured_unix_ms(), 4_000);
    }

    #[test]
    fn empty_and_oversized_pngs_are_ignored() {
        let mut history = ClipboardHistory::new();
        assert!(!history.record_png(&[], 1_000));
        let huge = vec![0u8; MAX_IMAGE_HISTORY_BYTES + 1];
        assert!(!history.record_png(&huge, 1_000));
        assert!(history.is_empty());
        let exact = vec![1u8; MAX_IMAGE_HISTORY_BYTES];
        assert!(history.record_png(&exact, 1_000));
    }

    #[test]
    fn entries_can_be_removed_and_cleared() {
        let mut history = ClipboardHistory::new();
        history.record("a", 1);
        history.record("b", 2);

        assert!(history.remove(0));
        assert_eq!(
            match history.get(0).unwrap() {
                ClipboardEntry::Text { text, .. } => text.as_str(),
                ClipboardEntry::Png { .. } => panic!("expected text"),
            },
            "a"
        );
        assert!(!history.remove(5));

        history.record("c", 3);
        assert_eq!(history.clear(), 2);
        assert!(history.is_empty());
        assert_eq!(history.clear(), 0);
    }

    #[test]
    fn password_manager_hints_mark_a_secret() {
        assert!(is_secret(&["x-kde-passwordManagerHint".to_string()]));
        // Toolkits prefix it in different ways; the suffix is what matters.
        assert!(is_secret(&[
            "text/plain".to_string(),
            "application/x-kde-passwordManagerHint".to_string()
        ]));
        assert!(is_secret(&["X-KDE-PASSWORDMANAGERHINT".to_string()]));
        assert!(is_secret(&["x-secret".to_string()]));
    }

    #[test]
    fn ordinary_offers_are_not_secret() {
        assert!(!is_secret(&[]));
        assert!(!is_secret(&[
            "text/plain;charset=utf-8".to_string(),
            "UTF8_STRING".to_string()
        ]));
    }

    #[test]
    fn utf8_text_is_preferred_over_plain_bytes() {
        let offer = vec![
            "STRING".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(
            preferred_text_mime(&offer).as_deref(),
            Some("text/plain;charset=utf-8")
        );

        assert_eq!(
            preferred_text_mime(&["UTF8_STRING".to_string()]).as_deref(),
            Some("UTF8_STRING")
        );
    }

    #[test]
    fn an_offer_without_text_is_skipped_by_text_policy() {
        assert_eq!(
            preferred_text_mime(&["image/png".to_string(), "image/bmp".to_string()]),
            None
        );
        assert_eq!(preferred_text_mime(&[]), None);
    }

    #[test]
    fn previews_collapse_whitespace_to_one_line() {
        assert_eq!(preview("hello\n\tworld  again"), "hello world again");
    }

    #[test]
    fn long_previews_are_ellipsized() {
        let preview = preview(&"x".repeat(MAX_PREVIEW_CHARS + 20));
        assert_eq!(preview.chars().count(), MAX_PREVIEW_CHARS);
        assert!(preview.ends_with('\u{2026}'));
    }

    #[test]
    fn preview_and_detail_keep_whole_characters_at_both_ends() {
        for glyph in ["👩🏽‍💻", "e\u{301}", "🇨🇳", "葛\u{e0100}"] {
            let count = glyph.chars().count();
            for cut in 1..=count {
                let before = "a".repeat(MAX_PREVIEW_CHARS - cut);
                assert_eq!(preview(&format!("{before}{glyph}x")), format!("{before}…"));
                let before = "a".repeat(512 - cut);
                assert_eq!(
                    detail_text(&format!("{before}{glyph}x"), false),
                    format!("{before}…")
                );
            }
            let before = "a".repeat(100);
            let source = format!("{before}{glyph}{}HIT", "b".repeat(11));
            let hit = source.find("HIT").unwrap();
            let offset = before.len() + glyph.len();
            assert_eq!(excerpt_start(&source, hit, 12, false), offset);
            assert_eq!(
                matched_preview(&source, hit, "hit"),
                format!("…{}HIT", "b".repeat(11))
            );
            // A query can also begin on a modifier or component of an emoji.
            let inside = before.len() + glyph.chars().next().unwrap().len_utf8();
            assert_eq!(excerpt_start(&source, inside, 0, true), before.len());
        }
    }

    #[test]
    fn direction_overrides_cannot_reorder_a_row_or_disguise_a_link() {
        let source = "https://example.test/\u{202e}exe.txt\u{202c}";
        let entry = text_entry(source);
        assert_eq!(preview(source), "https://example.test/ exe.txt");
        assert!(!ClipboardQuery::parse("type:link").matches(&entry, false));
        assert!(ClipboardQuery::parse("test/ exe.txt").matches(&entry, false));
        assert!(!picker_row(&entry, 0).contains(directional_control));
        assert!(matches!(entry, ClipboardEntry::Text { text, .. } if text == source));
    }

    #[test]
    fn preview_stops_consuming_once_the_ellipsis_is_decided() {
        let exact = "x".repeat(MAX_PREVIEW_CHARS);
        assert_eq!(preview(&exact), exact);

        let source =
            std::iter::repeat('x')
                .take(MAX_PREVIEW_CHARS + 1)
                .chain(std::iter::once_with(|| {
                    panic!("preview consumed input after truncation was decided")
                }));
        let shortened = preview_chars(source);
        assert_eq!(shortened.chars().count(), MAX_PREVIEW_CHARS);
        assert!(shortened.ends_with('\u{2026}'));
    }

    #[test]
    fn rows_show_the_position_and_the_shape_of_what_was_copied() {
        let single = text_entry("hello");
        let row = picker_row(&single, 0);
        assert!(row.contains(" 1"));
        assert!(row.contains("5c"), "single-line copies show a length");
        assert!(row.contains("hello"));

        let multi = text_entry("one\ntwo\nthree");
        let row = picker_row(&multi, 1);
        assert!(row.contains("3L"), "multi-line copies show a line count");
        assert!(row.contains("one two three"));
    }

    #[test]
    fn png_rows_are_text_labels_with_dims_and_size() {
        let png = sample_png(1920, 1080, 100);
        let entry = ClipboardEntry::Png {
            bytes: png,
            width: Some(1920),
            height: Some(1080),
            captured_unix_ms: 0,
        };
        let row = picker_row(&entry, 3);
        assert!(row.contains(" 4"));
        assert!(row.contains("PNG 1920\u{00d7}1080"));
        assert!(row.contains('\u{f1c5}'));

        let unknown = ClipboardEntry::Png {
            bytes: vec![1, 2, 3, 4],
            width: None,
            height: None,
            captured_unix_ms: 0,
        };
        let row = picker_row(&unknown, 0);
        assert!(row.contains("PNG \u{00b7} 4B"));

        let filter = ClipboardQuery::parse("type:image");
        let row = filter.picker_row(&copy(&entry, true), 3, None).unwrap();
        assert_eq!(row.text, "\u{f1c5}  \u{f08d}  PNG 1920×1080");
        assert_eq!(row.details, "Pinned  ·  4  ·  133B");
        let row = filter.picker_row(&copy(&unknown, false), 0, None).unwrap();
        assert_eq!(row.text, "\u{f1c5}  PNG");
        assert_eq!(row.details, "1  ·  4B");
    }

    #[test]
    fn the_filter_matches_a_case_insensitive_substring() {
        assert!(matches_query(&text_entry("Hello, World"), "hello"));
        assert!(matches_query(&text_entry("Hello, World"), "WORLD"));
        assert!(matches_query(
            &text_entry("https://example.com/docs"),
            "example.COm"
        ));
        // A match can live past what the one-line preview shows.
        assert!(matches_query(&text_entry("start\nmiddle\nend"), "middle"));
        assert!(!matches_query(&text_entry("Hello, World"), "goodbye"));
    }

    #[test]
    fn clipboard_text_conditions_match_distant_terms_and_exclusions() {
        let mut history = ClipboardHistory::new();
        history.record("omega before alpha", 1);
        history.record("alpha far away from omega draft", 2);
        history.record("alpha only", 3);
        history.record_png(&sample_png(320, 200, 0), 4);
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(index, _, _)| index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices("text:alpha text:omega"), [2, 3]);
        assert_eq!(indices("TEXT:OMEGA 文本：ALPHA -text:draft"), [3]);
        assert_eq!(indices("文本：alpha 文本：omega －文本：draft"), [3]);
        assert!(indices("alpha omega").is_empty());
        assert_eq!(indices("text:alpha before"), [3]);
        assert_eq!(indices("-text:draft"), [0, 1, 3]);
        assert_eq!(indices("type:text -text:draft"), [1, 3]);
        assert!(indices("type:image text:png").is_empty());
        for query in [
            "text:",
            "-text:",
            "文本：",
            "－文本：",
            "text:alpha -text:alpha",
        ] {
            assert!(indices(query).is_empty(), "{query}");
        }
        let repeated = ClipboardQuery::parse("text:ALPHA 文本：alpha text:alpha");
        assert_eq!(repeated.fields.len(), 1);
        assert!(ClipboardQuery::scope("text:alpha").is_none());
        assert!(ClipboardQuery::scope("type:text text:alpha").is_none());
    }

    #[test]
    fn clipboard_text_conditions_preserve_literals_and_unicode() {
        for original in ["CAFÉ 项目", "CAFE\u{301} 项目"] {
            let entry = copy(&text_entry(original), false);
            for query in [
                "text:café 文本：项目",
                "文本：cafe\u{301} text:项目",
                "type:text text:项目 -text:草稿",
            ] {
                assert!(
                    ClipboardQuery::parse(query)
                        .picker_row(&entry, 0, None)
                        .is_some(),
                    "{query} on {original}"
                );
            }
            assert!(
                ClipboardQuery::parse("-text:café")
                    .picker_row(&entry, 0, None)
                    .is_none()
            );
            assert!(
                matches!(&entry.payload, ClipboardEntry::Text { text, .. } if text == original)
            );
        }
        let mut history = ClipboardHistory::new();
        history.record("text:alpha -draft foo:bar", 1);
        for query in [
            "literal:text:alpha",
            "原文：text:alpha",
            "-draft",
            "foo:bar",
        ] {
            assert_eq!(history.picker_rows(query).count(), 1, "{query}");
        }
        assert_eq!(history.picker_rows("text:foo:bar").count(), 1);
        assert_eq!(history.picker_rows("literal:-text:alpha").count(), 0);
    }

    #[test]
    fn clipboard_text_conditions_find_deep_excerpts_after_metadata_admission() {
        let source = format!(
            "Header\n{}ALPHA\n{}ENDWORD",
            "noise ".repeat(1000),
            "padding ".repeat(1000)
        );
        let entry = copy(&text_entry(&source), false);
        assert!(
            ClipboardQuery::parse("type:image text:alpha")
                .picker_row(&entry, 0, None)
                .is_none()
        );
        assert!(entry.search.already_lower.get().is_none());
        assert!(entry.row_info.get().is_none());
        let row = ClipboardQuery::parse("text:alpha text:endword")
            .picker_row(&entry, 0, None)
            .unwrap();
        assert!(row.text.contains("ENDWORD"));
        assert!(row.detail_start > source.find("ALPHA").unwrap());
        assert!(detail_text(&source[row.detail_start..], row.detail_start > 0).contains("ENDWORD"));
        assert!(matches!(&entry.payload, ClipboardEntry::Text { text, .. } if text == &source));
    }

    #[test]
    fn clipboard_text_conditions_share_transient_lowercase_and_nfc_buffers() {
        let source = format!("{}A\u{301}BÉ end Z\u{30c}É", "LOG ".repeat(2000));
        let facts = SearchFacts::default();
        let search = SearchText::new(&facts, &source);
        assert_eq!(
            search.find("ábé", Some("a\u{301}be\u{301}")),
            source.find("A\u{301}BÉ")
        );
        let lower = search.lower.get().unwrap().as_ptr();
        let composed = search.composed.get().unwrap().as_ref().unwrap().as_ptr();
        assert_eq!(
            search.find("žé", Some("z\u{30c}e\u{301}")),
            source.find("Z\u{30c}É")
        );
        assert_eq!(search.lower.get().unwrap().as_ptr(), lower);
        assert_eq!(
            search.composed.get().unwrap().as_ref().unwrap().as_ptr(),
            composed
        );
    }

    #[test]
    fn clipboard_text_filter_refresh_keeps_identity_and_clears_removed_targets() {
        use crate::jwm::features::system_ui::SystemUiState;

        let mut history = ClipboardHistory::new();
        history.record("alpha between omega", 1);
        history.record("omega before alpha", 2);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "text:alpha text:omega".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        panel.move_selection(1);
        let selected = panel.clipboard_target().unwrap().0;
        history.record("new alpha and omega", 3);
        panel.refresh_clipboard(&history);
        assert_eq!(panel.clipboard_target().unwrap().0, selected);
        history
            .toggle_pin(panel.selected_clipboard().unwrap())
            .unwrap();
        panel.refresh_clipboard(&history);
        assert_eq!(panel.clipboard_target().unwrap().0, selected);
        assert!(panel.clipboard_scope().is_none());
        assert!(!panel.set_clipboard_filter(&history, |_| ClipboardScope::Links));
        assert_eq!(panel.clipboard_query(), Some("text:alpha text:omega"));
        history.remove(panel.selected_clipboard().unwrap());
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_target().is_none());
        history.record("arrival alpha to omega", 4);
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_target().is_none());
        panel.move_selection(1);
        assert!(panel.clipboard_target().is_some());
    }

    #[test]
    fn filter_finds_the_displayed_phrase_without_changing_the_payload() {
        let original = "Été\r\n \t à\u{2003}Paris\0\u{1b}2026";
        let mut history = ClipboardHistory::new();
        assert!(history.record(original, 1));
        let entry = history.get(0).unwrap();
        let displayed = preview(original);
        assert_eq!(displayed, "Été à Paris 2026");
        assert!(picker_row(entry, 0).ends_with(&displayed));
        assert!(matches_query(entry, &displayed));
        assert!(matches_query(entry, "ÉTÉ   À PARIS"));
        assert!(matches_query(entry, "à\tParis"));
        assert!(!matches_query(entry, "paris été"));
        assert!(!matches_query(entry, "été paris"));
        assert!(matches!(entry, ClipboardEntry::Text { text, .. } if text == original));
    }

    #[test]
    fn filter_preserves_word_boundaries_and_searches_past_the_preview() {
        let entry = text_entry(&format!("{}文档\n\t搜索", "a".repeat(MAX_PREVIEW_CHARS)));
        assert!(matches_query(&entry, "文档 搜索"));
        assert!(matches_query(&text_entry("aaa\nb"), "aa b"));
        assert!(matches_query(&entry, "文档 "));
        assert!(matches_query(&entry, " 搜索"));
        assert!(matches_query(&entry, " "));
        assert!(!matches_query(&entry, "文 档"));
        assert!(!matches_query(&text_entry("wording"), "word "));
        assert!(!matches_query(&text_entry("one"), " "));
        assert!(!matches_query(&text_entry("ascii"), "非"));
    }

    #[test]
    fn filter_shortcuts_roundtrip_real_fields_and_original_phrase() {
        let cycle_filter = |query: &str, backwards| {
            ClipboardQuery::with_scope(query, |scope| scope.adjacent(backwards))
        };
        let phrase = "Guide  界İ ";
        let mut query = phrase.to_owned();
        for prefix in [
            "is:pinned ",
            "type:link ",
            "type:image ",
            "is:multiline ",
            "type:color ",
            "type:text ",
            "is:unpinned ",
            "",
        ] {
            let next = cycle_filter(&query, false).unwrap();
            assert_eq!(next, format!("{prefix}{phrase}"));
            assert_eq!(cycle_filter(&next, true).unwrap(), query);
            query = next;
        }
        assert_eq!(query, phrase);
        assert_eq!(
            cycle_filter("类型：链接　项目", true).unwrap(),
            "is:pinned 项目"
        );
        assert_eq!(cycle_filter("TYPE:IMAGE", false).unwrap(), "is:multiline ");
        assert_eq!(
            cycle_filter("future:field", true).unwrap(),
            "is:unpinned future:field"
        );
        for custom in [
            "原文：is:pinned",
            "Literal:Guide",
            "is:pinned type:link Guide",
            "Guide 类型：文本",
            "is:unpinned 原文：内容",
        ] {
            assert!(cycle_filter(custom, false).is_err());
            assert!(cycle_filter(custom, true).is_err());
        }
    }

    #[test]
    fn clipboard_fields_intersect_with_phrase_and_png_metadata() {
        let mut history = ClipboardHistory::new();
        history.record_png(&sample_png(800, 600, 2048 - 33), 0);
        let image = history.get(0).unwrap();
        let text = text_entry("Project\n\tnotes png 800x600");
        for query in ["is:pinned type:image 800x600", "2.0k 类型：图片 状态：置顶"] {
            let filter = ClipboardQuery::parse(query);
            assert!(filter.matches(image, true), "{query}");
            assert!(!filter.matches(image, false));
            assert!(!filter.matches(&text, true));
        }
        for query in [
            "type:text PROJECT NOTES IS:UNPINNED",
            "状态:未置顶 类型：文本 project notes",
        ] {
            let filter = ClipboardQuery::parse(query);
            assert!(filter.matches(&text, false));
            assert!(!filter.matches(&text, true));
            assert!(!filter.matches(image, false));
        }
        for query in ["type:image type:text", "is:pinned is:unpinned"] {
            let filter = ClipboardQuery::parse(query);
            assert!(!filter.matches(&text, false));
            assert!(!filter.matches(image, true));
        }
    }

    #[test]
    fn non_ascii_clipboard_queries_reuse_the_ascii_check_after_recopying() {
        let mut history = ClipboardHistory::new();
        let log = "X".repeat(MAX_TEXT_BYTES);
        assert!(history.record(&log, 1));
        assert!(history.record("中文", 2));
        assert_eq!(history.picker_rows("中文").count(), 1);
        assert_eq!(history.entries[0].search.ascii.get(), Some(&false));
        assert!(history.record(&log, 3));
        let copy = &history.entries[0];
        assert_eq!(copy.search.ascii.get(), Some(&true));
        assert_eq!(history.picker_rows("é").count(), 0);
        assert!(copy.search.already_lower.get().is_none());
        assert!(copy.row_info.get().is_none());
        assert_eq!(history.picker_rows("xxx").count(), 1);
    }

    #[test]
    fn clipboard_counts_use_original_text_and_reuse_the_work_for_row_labels() {
        let mut history = ClipboardHistory::new();
        let source = "中\r\ne\u{301}\n";
        assert!(history.record(source, 1));
        assert_eq!(history.picker_rows("lines:2 size:>1K chars:6").count(), 0);
        let copy = &history.entries[0];
        assert!(copy.search.lines.get().is_none());
        assert!(copy.search.chars.get().is_none());
        assert_eq!(history.picker_rows("lines:2 chars:<6").count(), 0);
        assert!(copy.row_info.get().is_none());
        assert_eq!(copy.search.lines.get(), Some(&2));
        assert_eq!(copy.search.chars.get(), Some(&6));
        for query in [
            "chars:6 lines:2 size:9B 中 é",
            "chars:5-6 lines:2..4 size:9-12B 中 é",
            "行数：１－２ 字符数：６．．１０ 大小：８－９字节",
            "行数：≥２ 大小：９字节 字符数：＜＝６",
            "lines:>1 -chars:>6 is:multiline",
        ] {
            let (_, _, row) = history.picker_rows(query).next().expect(query);
            assert_eq!(row.details, "1  ·  2 lines");
        }
        assert!(history.record("short", 2));
        assert!(history.record(source, 3));
        assert_eq!(history.entries[0].search.chars.get(), Some(&6));
        let (_, _, row) = history.picker_rows("chars:<=5").next().unwrap();
        assert_eq!(row.details, "2  ·  5 chars");
        assert_eq!(history.entries[1].search.lines.get(), Some(&1));
    }

    #[test]
    fn clipboard_words_split_only_on_unicode_whitespace_and_keep_pin_order() {
        let mut history = ClipboardHistory::new();
        for text in [
            "\t 上海桌面\u{3000}one,two \r\n  e\u{301}\u{a0}last  ",
            "words:2",
            "上海，桌面\u{200b}体验",
            "two\twords",
        ] {
            assert!(history.record(text, 1));
        }
        assert!(history.record_png(&sample_png(20, 10, 0), 2));
        assert!(history.toggle_pin(4).unwrap());
        let indices = |query: &str| history.picker_rows(query).map(|r| r.0).collect::<Vec<_>>();
        for query in ["words:2-4", "词数：２．．４", "WORDS:>=2 词数：≤４"] {
            assert_eq!(indices(query), [4, 1], "{query}");
            assert_eq!(ClipboardQuery::scope(query), None);
        }
        assert_eq!(indices("words:1"), [2, 3]);
        assert_eq!(indices("words:4 text:上海 is:multiline"), [4]);
        assert_eq!(indices("－词数：２－４"), [0, 2, 3]);
        assert_eq!(indices("type:text -words:1"), [4, 1]);
        assert_eq!(indices("words:>=0"), [4, 1, 2, 3]);
        assert_eq!(indices("literal:words:2"), [3]);
        assert_eq!(ClipboardQuery::parse("words:2 词数：２").fields.len(), 1);
        assert!(history.entries[0].search.words.get().is_none());
    }

    #[test]
    fn clipboard_words_count_beyond_the_preview_only_on_demand_and_survive_recopy() {
        let mut history = ClipboardHistory::new();
        let source = "a ".repeat(MAX_TEXT_BYTES / 2);
        assert!(history.record(&source, 1));
        let copy = &history.entries[0];
        assert_eq!(history.picker_rows("").count(), 1);
        assert!(history.detail(copy.id, 0).is_some());
        assert_eq!(history.picker_rows("text:a").count(), 1);
        assert_eq!(history.picker_rows("words:>1 size:<8").count(), 0);
        assert_eq!(history.picker_rows("words:>1 -words:2..").count(), 0);
        assert!(copy.search.words.get().is_none());
        assert_eq!(history.picker_rows("words:131072").count(), 1);
        assert_eq!(copy.search.words.get(), Some(&131_072));
        assert!(history.record("another", 2));
        assert!(history.record(&source, 3));
        assert_eq!(history.entries[0].search.words.get(), Some(&131_072));
        assert!(history.entries[1].search.words.get().is_none());
    }

    #[test]
    fn clipboard_image_measurements_use_header_and_payload_length_before_thumbnail_work() {
        let mut history = ClipboardHistory::new();
        assert!(history.record_png(&sample_png(1920, 1080, 1024 - 33), 1));
        assert!(history.record_png(b"unknown", 2));
        assert!(history.record("1920x1080", 3));
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        assert!(indices("width:<1920").is_empty());
        assert!(indices("height:>1080").is_empty());
        assert!(indices("size:>1KiB").is_empty());
        assert!(
            history
                .entries
                .iter()
                .all(|copy| copy.row_info.get().is_none())
        );
        assert_eq!(indices("width:>=1920 height:1080 size:1K"), [2]);
        assert_eq!(indices("宽度：１９２０ 高度：≤1080 大小：＜1MiB"), [2]);
        assert_eq!(indices("width:1920-2560 height:768..1080"), [2]);
        assert_eq!(
            indices("宽度：１２８０．．１９２０ 高度：１０８０－１４４０"),
            [2]
        );
        assert_eq!(indices("-height:900..1080"), [0, 1]);
        assert_eq!(indices("-width:1920"), [0, 1]);
        assert_eq!(indices("type:image -size:>=1k"), [1]);
        assert_eq!(indices("lines:>=0"), [0]);
        assert_eq!(
            ClipboardQuery::parse("size:1KiB 大小：1024").fields.len(),
            1
        );
    }

    #[test]
    fn clipboard_ranges_include_both_bounds_and_share_only_a_trailing_size_unit() {
        let mut history = ClipboardHistory::new();
        for bytes in [1, 1024, 1025, 2048, 2049] {
            assert!(history.record(&"a".repeat(bytes), 1));
        }
        assert!(history.toggle_pin(3).unwrap());
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        for query in [
            "size:1-2KiB",
            "大小：１．．２ＫｉＢ",
            "size:1KiB-2048B",
            "size:1024..2048",
            "pos:2-4",
            "chars:1024..2048",
        ] {
            assert_eq!(indices(query), [3, 1, 2], "{query}");
            assert_eq!(ClipboardQuery::scope(query), None);
        }
        assert_eq!(indices("size:1KiB-2MiB"), [3, 0, 1, 2]);
        assert_eq!(indices("size:1B..1K"), [3, 4]);
        assert_eq!(indices("size:1..2K 位置：３－５"), [3, 2]);
        assert_eq!(indices("－大小：１－２Ｋ"), [0, 4]);
        assert_eq!(indices("size:0-4294967295 -pos:2..4"), [0, 4]);
        assert_eq!(
            ClipboardQuery::parse("size:1024 大小：１Ｋ－１０２４字节")
                .fields
                .len(),
            1
        );
    }

    #[test]
    fn clipboard_json_requires_one_complete_array_or_object() {
        for (text, kind) in [
            (" \r\n[\t]\n", JsonKind::Array),
            (
                r#"["a\"b","上海",{"x":[-1.5e+2,true,null]}]"#,
                JsonKind::Array,
            ),
            ("{}", JsonKind::Object),
            (r#"{"\u006b":[false,{"id":1}]}"#, JsonKind::Object),
        ] {
            assert_eq!(JsonKind::parse(text), Some(kind));
        }
        for invalid in [
            "42",
            "true",
            "null",
            r#""[]""#,
            "prefix []",
            "[1] [2]",
            "[{}] suffix",
            "[1,]",
            "[01]",
            "[NaN]",
            "[1e]",
            "[/*hi*/]",
            "{unquoted:1}",
            r#"{"x":true,}"#,
            r#"["\q"]"#,
            r#"{"\u12xy":0}"#,
            "[\"raw\ntab\t\"]",
            "\u{a0}[]",
            "{}\u{b}",
        ] {
            assert_eq!(JsonKind::parse(invalid), None, "{invalid:?}");
        }
        let large = format!(r#"["{}"]"#, "x".repeat(MAX_TEXT_BYTES - 4));
        assert_eq!(JsonKind::parse(&large), Some(JsonKind::Array));
    }

    #[test]
    fn clipboard_json_filters_share_lazy_results_and_follow_the_original_order() {
        let mut history = ClipboardHistory::new();
        let array = r#"["Paris","東京","42"]"#;
        for text in [
            array,
            "{\n\"city\":\"Paris\"\n}",
            "[1,]",
            "is:json is:array is:object",
        ] {
            assert!(history.record(text, 1));
        }
        assert!(history.record_png(&sample_png(20, 10, 0), 1));
        assert!(history.toggle_pin(4).unwrap());
        let indices = |query: &str| history.picker_rows(query).map(|r| r.0).collect::<Vec<_>>();
        assert_eq!(indices("type:text"), [4, 1, 2, 3]);
        assert!(indices("is:json pos:1").is_empty());
        assert!(
            history
                .entries
                .iter()
                .all(|copy| copy.search.json.get().is_none())
        );
        for query in ["IS:JSON", "状态：ＪＳＯＮ", "type:text is:json text:paris"] {
            assert_eq!(indices(query), [4, 3], "{query}");
            assert_eq!(ClipboardQuery::scope(query), None);
        }
        assert_eq!(indices("状态：数组 is:pinned"), [4]);
        assert_eq!(indices("is:array 東京"), [4]);
        assert_eq!(indices("is:json －状态：数组"), [3]);
        assert_eq!(indices("状态：对象 is:multiline"), [3]);
        assert_eq!(indices("is:object -is:array"), [3]);
        assert_eq!(indices("-is:json"), [0, 1, 2]);
        assert_eq!(indices("type:text -is:json"), [1, 2]);
        assert!(indices("is:array is:object").is_empty());
        assert_eq!(indices("literal:is:json"), [1]);
        assert_eq!(history.entries[2].search.json.get(), Some(&None));
        assert!(history.record(array, 2));
        assert_eq!(
            history.entries[0].search.json.get(),
            Some(&Some(JsonKind::Array))
        );
        assert_eq!(history.picker_rows("is:array").next().unwrap().0, 0);
    }

    #[test]
    fn clipboard_duplicates_follow_cached_unique_lines_eligibility() {
        let mut history = ClipboardHistory::new();
        let source = "Alpha\r\nBeta\nAlpha";
        for text in [
            source,
            "Alpha\nalpha\n Alpha",
            "a\na\n\u{202e}",
            "is:duplicates",
        ] {
            assert!(history.record(text, 1));
        }
        assert!(history.record_png(&sample_png(20, 10, 0), 2));
        assert_eq!(history.picker_rows("is:duplicates pos:1-2").count(), 0);
        assert!(history.entries[4].text_actions.get().is_none());
        for query in [
            "IS:DUPLICATES",
            "状态：重复行",
            "lines:2..4 is:duplicates beta",
        ] {
            let mut rows = history.picker_rows(query);
            assert_eq!(rows.next().unwrap().0, 4);
            assert!(rows.next().is_none());
            assert_eq!(ClipboardQuery::scope(query), None);
        }
        assert_eq!(history.picker_rows("-is:duplicates").count(), 4);
        assert_eq!(
            history.picker_rows("原文：is:duplicates").next().unwrap().0,
            1
        );
        assert!(history.record(source, 3));
        let copy = &history.entries[0];
        assert!(copy.text_actions.get().is_some());
        assert!(matches!(
            copy.text_actions().unwrap().actions[2],
            Some((ClipboardAction::UniqueLines, _))
        ));
        assert_eq!(history.picker_rows("is:duplicates").next().unwrap().0, 0);
    }

    #[test]
    fn clipboard_numeric_fields_are_custom_and_invalid_exclusions_have_no_results() {
        let mut history = ClipboardHistory::new();
        assert!(history.record("-size:> lines: widths:8", 1));
        for query in [
            "lines:",
            "-size:>",
            "－高度：",
            "width:-1",
            "chars:>= 1",
            "pos:1.5",
            "type:text -lines:2M",
            "-size:4096MiB",
            "size:4294967296",
            "chars:==4",
            "words:",
            "-words:>",
            "-words:2K",
            "－词数：２．．",
            "-words:4..2",
            "-words:4294967296",
            "-pos:2-",
            "－行数：２．．",
            "-chars:..4",
            "-lines:4..2",
            "－宽度：３－２",
            "height:1--3",
            "-width:1...3",
            "lines:1-2..3",
            "-size:1M-1023KiB",
            "-size:1KiB-2048",
            "-size:1-4096MiB",
            "-size:4096M-4097M",
            "-pos:0-4294967296",
            "chars:>=2..4",
            "-size:2..4KB",
            "-is:dup",
            "－状态：重复",
            "-is:jso",
            "is:arr",
            "-is:obj",
            "－状态：数",
            "状态：对",
            "－状态：ＪＳ",
        ] {
            assert_eq!(ClipboardQuery::scope(query), None, "{query}");
            assert_eq!(history.picker_rows(query).count(), 0, "{query}");
        }
        assert_eq!(ClipboardQuery::scope("lines:1"), None);
        assert_eq!(ClipboardQuery::scope("type:text pos:<=5"), None);
        assert_eq!(history.picker_rows("literal:-size:> lines:").count(), 1);
        assert_eq!(history.picker_rows("widths:8").count(), 1);
    }

    #[test]
    fn clipboard_age_uses_whole_seconds_and_rejects_invalid_or_unknown_times() {
        const NOW: u64 = 200_000_000;
        let matches = |query: &str, captured_unix_ms| {
            let entry = ClipboardEntry::Text {
                text: "Age:1h".into(),
                captured_unix_ms,
            };
            ClipboardQuery::parse_at(query, Some(NOW)).matches(&entry, false)
        };
        assert!(matches("age:0s", NOW - 999));
        assert!(matches("AGE:<15m", NOW - 899_999));
        assert!(!matches("age:<15m", NOW - 900_000));
        assert!(matches("age:1h-2d", NOW - 3_600_000));
        assert!(matches("age:1h-2d", NOW - 172_800_999));
        assert!(!matches("age:1h-2d", NOW - 172_801_000));
        assert!(matches("距今：１－３小时 －时间：≥２小时", NOW - 3_600_000));
        assert!(matches("age:１．．３Ｈ -age:>1h", NOW - 3_600_999));
        assert!(matches("literal:age:1h", 0));
        assert!(matches("text:age:1h", NOW + 1));
        for query in ["age:<1h", "-age:<1h", "-age:>=1h"] {
            assert!(!matches(query, 0));
            assert!(!matches(query, NOW + 1));
        }
        for bad in [
            "",
            "1",
            "1hr",
            "1h-",
            "2h-1h",
            "1m..2",
            "1.5h",
            "4294967296s",
            "49711d",
            "≥1-3h",
        ] {
            for field in ["age:", "-age:", "－距今："] {
                let query = format!("{field}{bad}");
                assert!(!matches(&query, NOW - 60_000), "{query}");
                assert_eq!(ClipboardQuery::scope(&query), None);
            }
        }
    }

    #[test]
    fn clipboard_age_uses_capture_time_across_pins_images_and_recopies() {
        const NOW: u64 = 10_000_000;
        let mut history = ClipboardHistory::new();
        let png = sample_png(480, 320, 0);
        history.record("error report", NOW - 3_600_000);
        history.record_png(&png, NOW - 900_000);
        history.record("fresh", NOW - 1_999);
        assert!(history.toggle_pin(2).unwrap());
        let rows = |history: &ClipboardHistory, query| {
            history
                .filtered_rows(ClipboardQuery::parse_at(query, Some(NOW)), None)
                .map(|(index, _, row)| (index, row.details))
                .collect::<Vec<_>>()
        };
        assert_eq!(ClipboardQuery::scope("type:text age:<1d"), None);
        assert!(rows(&history, "age:<15m type:image").is_empty());
        assert!(history.entries[1].row_info.get().is_none());
        let old = rows(&history, "age:>=15m");
        assert_eq!(old.iter().map(|row| row.0).collect::<Vec<_>>(), [2, 1]);
        assert!(old[0].1.ends_with("1h"));
        assert!(old[1].1.ends_with("15m"));
        assert_eq!(
            rows(&history, "age:1-3h is:pinned pos:3 text:error").len(),
            1
        );
        assert_eq!(rows(&history, "类型：图片 宽度：480 时间：15分钟").len(), 1);
        assert!(history.record_png(&png, NOW));
        assert!(rows(&history, "age:>=1s type:image").is_empty());
        assert!(history.record("error report", NOW - 1000));
        assert_eq!(rows(&history, "age:1s is:pinned")[0].0, 0);
        assert!(!history.record("error report", NOW));
        assert!(rows(&history, "age:1s is:pinned").is_empty());
        assert_eq!(rows(&history, "age:0s is:pinned").len(), 1);
    }

    #[test]
    fn clipboard_position_uses_recency_across_pins_bulk_selection_and_new_copies() {
        use crate::jwm::features::SystemUiState;
        let mut history = ClipboardHistory::new();
        for text in ["old", "two", "three"] {
            assert!(history.record(text, 1));
        }
        assert!(history.toggle_pin(2).unwrap());
        assert_eq!(history.picker_rows("位置：＝３").next().unwrap().0, 2);
        let mut excluded = SystemUiState::clipboard_picker(&history);
        for ch in "-pos:2-".chars() {
            excluded.push_clipboard_query(ch, &history);
        }
        assert_eq!(excluded.selected_clipboard(), None);
        excluded.mark_filtered_clipboard_text(&history);
        assert!(excluded.clipboard_marks().is_none());
        excluded.push_clipboard_query('3', &history);
        excluded.mark_filtered_clipboard_text(&history);
        assert_eq!(
            excluded
                .clipboard_marks()
                .unwrap()
                .joined(&history)
                .unwrap(),
            "three"
        );

        let mut panel = SystemUiState::clipboard_picker(&history);
        assert!(panel.search_prompt().unwrap().contains("pos:<=5 lines:1"));
        for ch in "pos:<=2 lines:1".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        assert_eq!(panel.selected_clipboard(), Some(0));
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(1));
        assert!(history.record("four", 2));
        panel.refresh_clipboard(&history);
        assert_eq!(panel.selected_clipboard(), None);
        panel.mark_filtered_clipboard_text(&history);
        assert_eq!(
            panel.clipboard_marks().unwrap().joined(&history).unwrap(),
            "four\nthree"
        );
    }

    #[test]
    fn clipboard_age_keeps_mark_snapshot_and_never_retargets_a_recopied_row() {
        use crate::jwm::features::SystemUiState;
        let mut history = ClipboardHistory::new();
        history.record("older", 1);
        history.record("newer", 2);
        let mut panel = SystemUiState::clipboard_picker(&history);
        for ch in "age:>=1h is:unmarked".chars() {
            panel.push_clipboard_query(ch, &history);
        }
        let snapshot = panel.clipboard_age_snapshot().unwrap();
        assert_eq!(panel.selected_clipboard(), Some(0));
        panel.toggle_clipboard_mark(&history);
        assert_eq!(panel.clipboard_age_snapshot(), Some(snapshot));
        assert!(panel.selected_clipboard().is_none());
        assert!(panel.cancel_clipboard_marks(&history));
        assert_eq!(panel.clipboard_age_snapshot(), Some(snapshot));
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(0));
        assert!(!history.record("newer", now_unix_ms()));
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_target().is_none());
        history.record("arrival", now_unix_ms());
        panel.refresh_clipboard(&history);
        assert!(panel.clipboard_target().is_none());
        panel.move_selection(1);
        assert_eq!(panel.selected_clipboard(), Some(2));
    }

    #[test]
    fn clipboard_mark_filters_combine_with_metadata_exclusions_and_literal_searches() {
        let mut history = ClipboardHistory::new();
        for text in ["is:marked -is:mark is:unma", "red", "blue"] {
            assert!(history.record(text, 1));
        }
        assert!(history.toggle_pin(1).unwrap());
        assert!(history.record_png(&sample_png(80, 40, 0), 2));
        let mut marks = ClipboardSelection::default();
        marks.toggle(history.entries[1].id, &history).unwrap();
        marks.toggle(history.entries[2].id, &history).unwrap();
        let indices = |query| {
            history
                .filtered_rows(ClipboardQuery::parse(query), Some(&marks))
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        for query in [
            "IS:MARKED",
            "状态：已标记",
            "-is:unmarked",
            "－状态：未标记",
        ] {
            assert_eq!(indices(query), [2, 1], "{query}");
            assert_eq!(ClipboardQuery::scope(query), None);
        }
        assert_eq!(indices("is:unmarked"), [0, 3]);
        assert_eq!(indices("-is:marked type:text"), [3]);
        assert_eq!(indices("状态：未标记 类型：图片"), [0]);
        assert_eq!(indices("is:marked chars:3 is:pinned"), [2]);
        assert_eq!(indices("blue 状态：已标记"), [1]);
        assert_eq!(indices("literal:is:marked"), [3]);
        assert_eq!(indices("原文：-is:mark"), [3]);
        for query in [
            "-is:mark",
            "is:unma",
            "－状态：已标",
            "is:marked is:unmarked",
        ] {
            assert!(indices(query).is_empty(), "{query}");
            assert!(ClipboardQuery::with_scope(query, |_| ClipboardScope::All).is_err());
        }
        assert_eq!(marks.joined(&history).unwrap(), "blue\nred");
    }

    #[test]
    fn excluded_clipboard_fields_keep_phrase_order_literal_dashes_and_custom_scope() {
        let mut history = ClipboardHistory::new();
        for text in [
            "Task draft",
            "Task\nDraft",
            "https://example.org/task",
            "#ABC",
            "-task -kind:demo",
            "-type:link",
            "--type:link",
        ] {
            assert!(history.record(text, 1));
        }
        assert!(history.record_png(&sample_png(80, 40, 0), 2));
        assert!(history.toggle_pin(7).unwrap());
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices("task -IS:Multiline draft"), [7]);
        assert_eq!(
            indices("类型：文本 －类型：链接 -type:color -is:multiline task"),
            [7, 3]
        );
        assert_eq!(indices("type:text -is:pinned task draft"), [6]);
        assert_eq!(indices("-状态：未置顶"), [7]);
        assert_eq!(indices("-type:text"), [0]);
        assert_eq!(indices("-type:image type:link"), [5]);
        assert!(indices("-type:link type:link").is_empty());
        assert!(indices("-type:color type:color").is_empty());
        assert_eq!(indices("-task -kind:demo"), [3]);
        assert_eq!(indices("--type:link"), [1]);
        // Both copies contain the literal substring. The picker keeps
        // the more recent "--type:link" first, even for an exact older copy.
        assert_eq!(indices("原文：-type:link"), [1, 2]);
        assert_eq!(indices("literal:--type:link"), [1]);
        assert_eq!(
            ClipboardQuery::parse("-type:link －类型：链接")
                .fields
                .len(),
            1
        );
        for query in [
            "-type:link",
            "－类型：链接",
            "type:text -type:link",
            "task -is:multiline",
        ] {
            assert_eq!(ClipboardQuery::scope(query), None);
            assert!(ClipboardQuery::with_scope(query, |_| ClipboardScope::All).is_err());
        }
        assert_eq!(
            ClipboardQuery::scope("-unknown:word"),
            Some((ClipboardScope::All, "-unknown:word"))
        );
    }

    #[test]
    fn clipboard_shape_filters_cache_rejections_and_follow_the_same_copy() {
        let mut history = ClipboardHistory::new();
        let link = format!("https://example.org/{}", "a".repeat(10000));
        assert!(history.record(&link, 1));
        assert!(history.record("one\ntwo", 2));
        assert_eq!(
            history
                .picker_rows("type:image -type:link -is:multiline")
                .count(),
            0
        );
        assert!(
            history
                .entries
                .iter()
                .all(|copy| copy.link.get().is_none() && copy.multiline.get().is_none())
        );
        assert_eq!(history.picker_rows("-type:link -is:multiline").count(), 0);
        assert_eq!(history.entries[1].link.get(), Some(&true));
        assert_eq!(history.entries[1].multiline.get(), None);
        assert_eq!(history.entries[0].multiline.get(), Some(&true));
        assert!(
            history
                .entries
                .iter()
                .all(|copy| copy.row_info.get().is_none())
        );
        assert!(history.record(&link, 3));
        assert_eq!(history.entries[0].link.get(), Some(&true));
        assert_eq!(history.picker_rows("type:link -is:multiline").count(), 1);
        assert_eq!(history.entries[0].multiline.get(), Some(&false));
    }

    #[test]
    fn color_filter_follows_the_preview_parser_and_preserves_literal_searches() {
        let mut history = ClipboardHistory::new();
        for text in [
            "#AbC8",
            " rgb(1, 2, 3) ",
            "HSLA(90, 50%, 50%, 0.5)",
            "#abcdefg",
            "rgba(256, 0, 0, 1)",
            "type:color #abc",
            "https://example.org/#abc",
        ] {
            assert!(history.record(text, 1));
        }
        history.record_png(&sample_png(1, 1, 0), 1);
        history.toggle_pin(7).unwrap();
        for query in ["TYPE:COLOR", "类型：颜色", "type：颜色 类型:color"] {
            let rows = history.picker_rows(query).collect::<Vec<_>>();
            assert_eq!(rows.len(), 3);
            assert!(
                rows.iter()
                    .all(|(_, id, _)| history.detail(*id, 0).unwrap().category == "Color")
            );
        }
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(index, _, _)| index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices("状态：置顶 type:color #abc"), [7]);
        assert_eq!(indices("类型：颜色 is:unpinned rgb"), [6]);
        assert!(indices("type:color type:image").is_empty());
        assert_eq!(indices("原文：type:color"), [2]);
        assert_eq!(
            ClipboardQuery::scope("类型：颜色　色"),
            Some((ClipboardScope::Colors, "色"))
        );
    }

    #[test]
    fn clipboard_link_search_checks_the_actual_host_and_dns_label_boundaries() {
        let mut history = ClipboardHistory::new();
        for raw in [
            "  HTTPS://Example.ORG:8443/notes?utm_id=1  ",
            "http://docs.EXAMPLE.org./notes?x=1",
            "https://a.docs.example.org/notes?FBCLID=2",
            "https://notexample.org/",
            "https://example.org.invalid/",
            "https://invalid.test/example.org?q=example.org#example.org",
            "https://user@example.org/",
            "https://bad..example.org/",
            "Read https://example.org/",
            "host:example.org",
        ] {
            assert!(history.record(raw, 1));
        }
        assert!(history.toggle_pin(9).unwrap());
        let indices = |query| {
            history
                .picker_rows(query)
                .map(|(i, _, _)| i)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices("HOST:example.org."), [9]);
        assert_eq!(indices("主机：docs.example.org"), [8]);
        assert_eq!(indices("domain:example.org"), [9, 7, 8]);
        assert_eq!(
            indices("域名：ＥＸＡＭＰＬＥ。ｏｒｇ －主机：example.org 状态：可清理"),
            [7]
        );
        assert_eq!(indices("domain:docs.example.org -is:cleanable notes"), [8]);
        assert_eq!(indices("is:pinned domain:example.org"), [9]);
        assert_eq!(indices("literal:host:example.org"), [0]);
        for query in [
            "host:example.org",
            "is:cleanable",
            "type:link 域名：example.org",
        ] {
            assert_eq!(ClipboardQuery::scope(query), None);
            assert!(ClipboardQuery::with_scope(query, |_| ClipboardScope::All).is_err());
        }
    }

    #[test]
    fn clipboard_host_search_uses_idna_and_normalized_addresses() {
        for (raw, query) in [
            ("https://Bücher.example/", "主机：xn--bcher-kva.example"),
            ("http://xn--bcher-kva.example/", "host:bücher.example"),
            ("https://子.例子.测试/", "域名：例子。测试"),
            ("http://localhost:3000/", "host:localhost"),
            ("http://127.0.0.1:8080/", "domain:127.0.0.1"),
            ("http://[::1]:8080/", "host:[0:0:0:0:0:0:0:1]"),
        ] {
            let entry = text_entry(raw);
            assert!(
                ClipboardQuery::parse(query).matches(&entry, false),
                "{query}"
            );
            assert!(!ClipboardQuery::parse(&format!("-{query}")).matches(&entry, false));
        }
        assert_eq!(
            ClipboardQuery::parse("host:bücher.example 主机：xn--bcher-kva.example.")
                .fields
                .len(),
            1
        );
    }

    #[test]
    fn clipboard_invalid_host_and_partial_cleanable_exclusions_leave_no_actionable_row() {
        let mut history = ClipboardHistory::new();
        history.record("https://example.org/?utm_medium=1", 1);
        history.record("host: -host: -domain: -is:cle", 2);
        history.record_png(&sample_png(80, 40, 0), 3);
        for query in [
            "host:",
            "-host:",
            "－域名：",
            "-host:https://example.org",
            "-host:example.org:80",
            "-domain:example.org/path",
            "－主机：user@example.org",
            "-host:a%2eb",
            "-host:[::1",
            "-host:127.1",
            "-domain:0x7f000001",
            "-domain:*.example.org",
            "-host:.org",
            "-domain:bad..org",
            "-domain:bad-.org",
            "-domain:-bad.org",
            "-is:cle",
            "－状态：可清",
            &format!("-host:{}.org", "x".repeat(64)),
        ] {
            assert_eq!(ClipboardQuery::scope(query), None, "{query}");
            assert_eq!(history.picker_rows(query).count(), 0, "{query}");
        }
        assert_eq!(history.picker_rows("原文：-host:").count(), 1);
        assert_eq!(history.picker_rows("-host:example.org").count(), 2);
    }

    #[test]
    fn clipboard_cleanable_matches_the_action_and_reuses_only_link_facts() {
        for raw in [
            "https://example.org/?a=1&utm_source=x&&gclid#tag",
            "https://example.org/?utm%5Fsource=x",
            "https://example.org/?x=utm_source",
            "https://example.org/?utm_source=x&%74oken=private",
            "https://example.org/?utm_source=x#/reset?code=private",
            "https://example.org/?utm_source=x;next",
            "https://user:pass@example.org/?utm_source=x",
            "https://example.org/\u{202e}?utm_id=1",
            &format!("https://example.org/{}?utm_id=1", "a".repeat(8192)),
        ] {
            let mut history = ClipboardHistory::new();
            assert!(history.record(raw, 1));
            let copy = &history.entries[0];
            assert_eq!(history.picker_rows("type:image is:cleanable").count(), 0);
            assert!(copy.search.link.get().is_none());
            let clean = variant(raw, ClipboardAction::CleanLink);
            assert_eq!(
                history.picker_rows("is:cleanable").count(),
                usize::from(clean.is_some())
            );
            assert!(copy.search.link.get().is_some());
            let host = variant(raw, ClipboardAction::Host);
            assert_eq!(
                history.picker_rows("host:example.org").count(),
                usize::from(host.is_some())
            );
            let detail = history.detail(copy.id, 0).unwrap();
            if raw.contains("private") {
                assert!(!detail.body.contains("private"));
                assert!(!format!("{:?}", copy.search.link).contains("private"));
            }
            assert_eq!(detail.clipboard.and_then(|p| p.cleaned_link), clean);
        }
    }

    #[test]
    fn link_and_multiline_filters_are_local_text_shapes() {
        let link = text_entry("  HTTPS://例子.test/文档?q=Notes\n");
        let prose = text_entry("See https://例子.test\r\nNotes");
        let image = ClipboardEntry::Png {
            bytes: vec![1],
            width: None,
            height: None,
            captured_unix_ms: 0,
        };
        for query in ["TYPE:link is:pinned notes", "类型：链接 状态：置顶 文档"] {
            let filter = ClipboardQuery::parse(query);
            assert!(filter.matches(&link, true));
            assert!(!filter.matches(&link, false));
            assert!(!filter.matches(&prose, true));
            assert!(!filter.matches(&image, true));
        }
        for query in ["is:multiline", "状态：多行 类型：文本"] {
            let filter = ClipboardQuery::parse(query);
            assert!(filter.matches(&prose, false));
            assert!(!filter.matches(&link, true));
            assert!(!filter.matches(&image, false));
        }
        let filter = ClipboardQuery::parse("type:link 类型：链接");
        assert_eq!(filter.fields.len(), 1);
        assert!(filter.matches(&text_entry("http://localhost:8080"), false));
        for bad in [
            "file:///tmp/a",
            "https://",
            "http:///docs",
            "https://?q",
            "http://a b",
            "https://a\0b",
        ] {
            assert!(!filter.matches(&text_entry(bad), false), "{bad:?}");
        }
        let literal = text_entry("type:link is:multiline");
        assert!(ClipboardQuery::parse("原文：type:link is:multiline").matches(&literal, false));
    }

    #[test]
    fn split_utf8_at_the_preview_limit_keeps_early_hits_and_deep_search() {
        for ch in ['é', '界', '🌈'] {
            for split in 1..ch.len_utf8() {
                let end = 4 * MAX_PREVIEW_CHARS - split;
                let text = format!("{}{}tail", "p".repeat(end), ch);
                assert_eq!(prefix_hit(&text, "pp"), Some(0));
                let across = format!("p{ch}t");
                assert_eq!(prefix_hit(&text, &across), None);
                assert_eq!(text_match(&text, &across), Some(end - 1));
                assert_eq!(text_match(&text, "tail"), Some(end + ch.len_utf8()));
            }
        }
    }

    #[test]
    fn picker_excerpts_retain_case_and_limits_across_unicode_and_whitespace() {
        let prefix = "İ一\t  ".repeat(100);
        let source = format!(
            "{prefix}Before ÉTÉ\n\0中文\t\tNotes after {}",
            "文".repeat(100)
        );
        let entry = text_entry(&source);
        for query in [
            "été",
            "été 中文",
            "ÉTÉ 中文 notes",
            " 中文 notes",
            "状态：多行 中文",
        ] {
            let filter = ClipboardQuery::parse(query);
            let hit = text_match(&source, &filter.phrase).unwrap();
            let excerpt = matched_preview(&source, hit, &filter.phrase);
            assert!(excerpt.starts_with('…') && excerpt.ends_with('…'));
            assert_eq!(excerpt.chars().count(), MAX_PREVIEW_CHARS);
            assert!(
                excerpt.contains("ÉTÉ 中文 Notes after"),
                "{query} {excerpt}"
            );
            assert!(!excerpt.contains(char::is_control));
            assert!(
                filter
                    .picker_row(&copy(&entry, true), 0, None)
                    .unwrap()
                    .text
                    .ends_with(&excerpt)
            );
        }
        // Opening or clearing the picker and requesting IPC previews preserve
        // the same prefix. The underlying copy retains all original characters.
        assert!(!preview(&source).contains("Notes"));
        assert!(picker_row(&entry, 0).ends_with(&preview(&source)));
        assert!(matches!(&entry, ClipboardEntry::Text { text, .. } if text == &source));
    }

    #[test]
    fn composed_and_decomposed_phrases_map_back_to_the_original_bytes() {
        // The long prefix changes byte length under lowercasing and NFC.
        // The mixed forms force normalization even after trying NFD.
        let prefix = "İ一e\u{301}\t  \n".repeat(100);
        for (original, query) in [
            ("Été", "e\u{301}te\u{301}"),
            ("E\u{301}TE\u{301}", "été"),
            ("ÖtÉ\n  Cafe\u{301}\t\t中文", "öté café 中文"),
            ("한글\tCafe\u{301}", "한글 café"),
            ("한글", "한글"),
            ("한글", "한글"),
        ] {
            let source = format!("{prefix}{original}!");
            let stored = copy(&text_entry(&source), true);
            let filter = ClipboardQuery::parse(&format!("is:pinned {query}"));
            assert_eq!(
                text_match(&source, &filter.phrase),
                Some(prefix.len()),
                "{query}"
            );
            for _ in 0..2 {
                let row = filter.picker_row(&stored, 0, None).unwrap();
                assert_eq!(row.detail_start, prefix.len(), "{query}");
                assert!(row.text.ends_with(&format!("{}!", preview(original))));
            }
            assert!(!preview(&source).contains(original));
            assert!(matches!(stored.payload, ClipboardEntry::Text { text, .. } if text == source));
        }
    }

    #[test]
    fn unicode_misses_cache_only_facts_about_the_immutable_copy() {
        let source = "项目 公告 ".repeat(2_000);
        let copy = copy(&text_entry(&source), false);
        let hits = |query| ClipboardQuery::parse(query).picker_row(&copy, 0, None);
        assert!(hits("is:pinned 未知").is_none());
        assert!(copy.search.already_lower.get().is_none());
        assert!(hits("未知").is_none());
        assert_eq!(copy.search.already_lower.get(), Some(&true));
        assert_eq!(copy.search.composed_prefix.get(), Some(&source.len()));
        assert!(hits("收件箱").is_none());
        assert!(hits("公告").is_some());
        assert!(!format!("{:?}", copy.search).contains("公告"));
    }

    #[test]
    fn picker_keeps_visible_hits_and_reserves_room_for_long_queries() {
        let text = format!("Visible {} {}", "a".repeat(120), "Y".repeat(67));
        let entry = text_entry(&text);
        for query in ["visible", "type:text", ""] {
            let row = ClipboardQuery::parse(query)
                .picker_row(&copy(&entry, false), 0, None)
                .unwrap();
            assert_eq!(row.text, format!("\u{f0ea}  {}", preview(&text)));
            assert_eq!(row.details, format!("1  ·  {} chars", text.chars().count()));
        }
        let query = "y".repeat(67);
        let filter = ClipboardQuery::parse(&query);
        assert!(
            filter
                .picker_row(&copy(&entry, false), 0, None)
                .unwrap()
                .text
                .ends_with(&"Y".repeat(67))
        );
    }

    #[test]
    fn clipboard_filters_leave_unknown_fields_and_escaped_queries_literal() {
        let text = text_entry("is:pinned type:image is:unknown https://host wordiness");
        for query in [
            "literal:is:pinned type:image",
            "原文：type:image",
            "is:unknown",
            "https://host",
            "is:pin",
        ] {
            assert!(
                ClipboardQuery::parse(query).matches(&text, false),
                "{query}"
            );
        }
        for query in [
            "is:pinned",
            "type:image",
            "type:text word ",
            " https://host word ",
        ] {
            assert!(
                !ClipboardQuery::parse(query).matches(&text, false),
                "{query}"
            );
        }
    }

    #[test]
    fn png_filter_finds_its_displayed_label_and_size() {
        let mut history = ClipboardHistory::new();
        assert!(history.record_png(&sample_png(800, 600, 2048 - 33), 0));
        let entry = history.get(0).unwrap();
        for query in ["PNG 800×600  2.0K", "png 800X600", "image 800x600", "2.0k"] {
            assert!(matches_query(entry, query), "{query}");
        }
        assert!(!matches_query(entry, "png 600×800"));
        assert!(history.record_png(&[1, 2, 3, 4], 1));
        let unknown = history.get(0).unwrap();
        assert!(matches_query(unknown, "PNG · 4B"));
        assert!(!matches_query(unknown, "png 800x600"));
    }

    #[test]
    fn png_filter_matches_synthetic_tokens() {
        let entry = ClipboardEntry::Png {
            bytes: sample_png(800, 600, 0),
            width: Some(800),
            height: Some(600),
            captured_unix_ms: 0,
        };
        assert!(matches_query(&entry, ""));
        assert!(matches_query(&entry, "png"));
        assert!(matches_query(&entry, "IMAGE"));
        assert!(matches_query(&entry, "800"));
        assert!(matches_query(&entry, "600"));
        assert!(matches_query(&entry, "800x600"));
        assert!(!matches_query(&entry, "jpeg"));
    }

    #[test]
    fn an_empty_query_keeps_every_entry() {
        assert!(matches_query(&text_entry("anything"), ""));
        assert!(matches_query(&text_entry(""), ""));
    }

    #[test]
    fn the_filter_lowercases_both_sides_for_unicode() {
        assert!(matches_query(&text_entry("Café au lait"), "CAFÉ"));
        assert!(matches_query(&text_entry("RÉSUMÉ.md"), "résumé"));
    }

    #[test]
    fn every_glyph_stays_in_the_widely_available_range() {
        let text = text_entry("hello");
        let png = ClipboardEntry::Png {
            bytes: sample_png(1, 1, 0),
            width: Some(1),
            height: Some(1),
            captured_unix_ms: 0,
        };
        for entry in [&text, &png] {
            let row = picker_row(entry, 0);
            for ch in row
                .chars()
                .filter(|ch| ('\u{f000}'..'\u{f900}').contains(ch))
            {
                assert!(
                    (ch as u32) < 0xf600,
                    "{ch:?} is outside the FontAwesome-4 range"
                );
            }
        }
    }

    #[test]
    fn png_ihdr_dimensions_are_parsed_when_present() {
        let png = sample_png(1280, 720, 0);
        assert_eq!(png_dimensions(&png), (Some(1280), Some(720)));
        assert_eq!(png_dimensions(&[0, 1, 2]), (None, None));
    }

    #[test]
    fn png_metadata_rejects_truncated_chunks_and_invalid_dimensions() {
        let valid = sample_png(1280, 720, 0);
        for length in 24..33 {
            assert_eq!(png_dimensions(&valid[..length]), (None, None));
        }
        for (width, height) in [(0, 1), (1, 0), (u32::MAX, 1), (1, 0x8000_0000)] {
            let png = sample_png(width, height, 0);
            assert_eq!(png_dimensions(&png), (None, None));
            let mut history = ClipboardHistory::new();
            assert!(history.record_png(&png, 1_000));
            let entry = history.entries().next().expect("PNG entry was recorded");
            assert!(!picker_row(entry, 0).contains('×'));
        }
        assert_eq!(
            png_dimensions(&sample_png(i32::MAX as u32, 1, 0)),
            (Some(i32::MAX as u32), Some(1))
        );
    }

    #[test]
    fn clipboard_json_exposes_png_metadata_never_bytes() {
        let mut backend = PngOfferBackend::with_set_png();
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        jwm.features.clipboard.record("中😀a\r\n", 1_000);
        jwm.features
            .clipboard
            .record_png(&sample_png(10, 20, 5), 2_000);
        let chars = &jwm.features.clipboard.entries[1].search.chars;
        assert!(chars.get().is_none());
        let report = jwm.clipboard_json();
        assert_eq!(chars.get(), Some(&5));
        let items = &report["entries"];
        assert_eq!(items[0]["kind"], "png");
        assert_eq!(items[0]["width"], 10);
        assert_eq!(items[0]["height"], 20);
        assert!(items[0].get("data").is_none());
        assert!(items[0].get("png").is_none());
        assert_eq!(items[1]["kind"], "text");
        assert_eq!(items[1]["chars"], 5);
    }

    /// Minimal backend that records PNG offers through `set_clipboard_png`.
    struct PngOfferBackend {
        window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
        input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
        property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
        output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
        key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
        cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
        color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
        offered_png: Option<Vec<u8>>,
        image_sender: Option<crate::backend::clipboard_offer::ClipboardImageSender>,
        set_clipboard_png_calls: usize,
    }

    impl PngOfferBackend {
        fn with_set_png() -> Self {
            Self {
                window_ops: crate::backend::wayland_dummy_ops::DummyWindowOps,
                input_ops: crate::backend::wayland_dummy_ops::DummyInputOps,
                property_ops: crate::backend::wayland_dummy_ops::DummyPropertyOps,
                output_ops: crate::backend::wayland_dummy_ops::DummyOutputOps,
                key_ops: crate::backend::wayland_dummy_ops::DummyKeyOps,
                cursor_provider: crate::backend::wayland_dummy_ops::DummyCursorProvider,
                color_allocator: crate::backend::wayland_dummy_ops::DummyColorAllocator,
                offered_png: None,
                image_sender: None,
                set_clipboard_png_calls: 0,
            }
        }

        fn with_image_sender(
            sender: crate::backend::clipboard_offer::ClipboardImageSender,
        ) -> Self {
            let mut backend = Self::with_set_png();
            backend.image_sender = Some(sender);
            backend
        }
    }

    impl crate::backend::api::CompositorBenchmark for PngOfferBackend {}
    impl crate::backend::api::BackendDiagnostics for PngOfferBackend {}
    impl crate::backend::api::CompositorControl for PngOfferBackend {}
    impl crate::backend::api::CompositorMedia for PngOfferBackend {}
    impl crate::backend::api::CompositorWorkspaceEffects for PngOfferBackend {}
    impl crate::backend::api::CompositorWindowEffects for PngOfferBackend {}
    impl crate::backend::api::CompositorAnnotation for PngOfferBackend {}
    impl crate::backend::api::DisplayControl for PngOfferBackend {}
    impl crate::backend::api::RenderScheduler for PngOfferBackend {}

    impl crate::backend::api::Backend for PngOfferBackend {
        fn set_clipboard_png(&mut self, png: &[u8]) -> bool {
            self.set_clipboard_png_calls += 1;
            self.offered_png = Some(png.to_vec());
            true
        }

        fn clipboard_image_sender(
            &self,
        ) -> Option<crate::backend::clipboard_offer::ClipboardImageSender> {
            self.image_sender.clone()
        }

        fn capabilities(&self) -> crate::backend::api::Capabilities {
            crate::backend::api::Capabilities::default()
        }

        fn root_window(&self) -> Option<crate::backend::common_define::WindowId> {
            Some(crate::backend::common_define::WindowId::from_raw(0))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn check_existing_wm(&self) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }

        fn window_ops(&self) -> &dyn crate::backend::api::WindowOps {
            &self.window_ops
        }

        fn input_ops(&self) -> &dyn crate::backend::api::InputOps {
            &self.input_ops
        }

        fn property_ops(&self) -> &dyn crate::backend::api::PropertyOps {
            &self.property_ops
        }

        fn output_ops(&self) -> &dyn crate::backend::api::OutputOps {
            &self.output_ops
        }

        fn key_ops(&self) -> &dyn crate::backend::api::KeyOps {
            &self.key_ops
        }

        fn key_ops_mut(&mut self) -> &mut dyn crate::backend::api::KeyOps {
            &mut self.key_ops
        }

        fn cursor_provider(&mut self) -> &mut dyn crate::backend::api::CursorProvider {
            &mut self.cursor_provider
        }

        fn color_allocator(&mut self) -> &mut dyn crate::backend::api::ColorAllocator {
            &mut self.color_allocator
        }

        fn run(
            &mut self,
            _handler: &mut dyn crate::backend::api::EventHandler,
        ) -> Result<(), crate::backend::error::BackendError> {
            Ok(())
        }
    }

    #[test]
    fn offer_clipboard_png_prefers_set_clipboard_png_when_sender_absent() {
        let mut backend = PngOfferBackend::with_set_png();
        let jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let png = sample_png(8, 8, 2);
        assert!(jwm.offer_clipboard_png(&mut backend, &png));
        assert_eq!(backend.set_clipboard_png_calls, 1);
        assert_eq!(backend.offered_png.as_deref(), Some(png.as_slice()));
    }

    #[test]
    fn offer_clipboard_png_prefers_image_sender_over_set_clipboard_png() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = crate::backend::clipboard_offer::ClipboardImageSender::new(tx);
        let mut backend = PngOfferBackend::with_image_sender(sender);
        let jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        let png = sample_png(4, 4, 1);
        assert!(jwm.offer_clipboard_png(&mut backend, &png));
        assert_eq!(backend.set_clipboard_png_calls, 0);
        match rx.try_recv() {
            Ok(crate::backend::clipboard_offer::ClipboardOffer::Png(got)) => {
                assert_eq!(got, png);
            }
            other => panic!("expected PNG offer on image sender, got {other:?}"),
        }
    }

    #[test]
    fn activate_and_ipc_png_paths_call_offer_clipboard_png() {
        const TOGGLES: &str = include_str!("toggles.rs");
        const IPC: &str = include_str!("../ipc_handler.rs");
        assert!(
            TOGGLES.contains("self.offer_clipboard_png(backend, bytes)"),
            "picker activate must re-offer PNG through offer_clipboard_png"
        );
        assert!(
            !TOGGLES.contains("self.offer_clipboard_png(backend, bytes.clone())"),
            "picker activate must not clone PNG bytes before offering"
        );
        assert!(
            IPC.contains("self.offer_clipboard_png(backend, bytes)"),
            "clipboard_copy IPC must re-offer PNG through offer_clipboard_png"
        );
        assert!(
            !IPC.contains("self.offer_clipboard_png(backend, bytes.clone())"),
            "clipboard_copy IPC must not clone PNG bytes before offering"
        );
        const OFFER: &str = include_str!("clipboard.rs");
        let offer = OFFER
            .split_once("fn offer_clipboard_png(")
            .expect("offer_clipboard_png")
            .1;
        assert!(
            offer.contains("clipboard_image_sender()")
                && offer.contains("set_clipboard_png(")
                && offer.contains("publish_png_bytes_via_wl_copy"),
            "PNG offer must prefer sender, then set_clipboard_png, then wl-copy"
        );
        let sender_at = offer.find("clipboard_image_sender()").expect("sender");
        let set_at = offer.find("set_clipboard_png(").expect("set_clipboard_png");
        let wl_at = offer
            .find("publish_png_bytes_via_wl_copy")
            .expect("wl-copy");
        assert!(sender_at < set_at && set_at < wl_at);
    }

    #[test]
    fn clipboard_color_formats_keep_alpha_and_canonicalize_opaque_values() {
        let convert = |text: &str| {
            let rgba = parse_color_literal(text).unwrap();
            ColorFormat::ALL.map(|f| color_literal(rgba, f))
        };
        assert_eq!(
            convert(" #F0a "),
            ["#FF00AA", "rgb(255, 0, 170)", "hsl(320, 100%, 50%)"]
        );
        assert_eq!(
            convert("#0000"),
            ["#00000000", "rgba(0, 0, 0, 0)", "hsla(0, 0%, 0%, 0)"]
        );
        assert_eq!(
            convert("RGBA(0, 255, 255, 0.5)"),
            [
                "#00FFFF80",
                "rgba(0, 255, 255, 0.5)",
                "hsla(180, 100%, 50%, 0.5)"
            ]
        );
        assert_eq!(
            convert("rgb(255, 255, 255)"),
            ["#FFFFFF", "rgb(255, 255, 255)", "hsl(0, 0%, 100%)"]
        );
        assert_eq!(convert("HSLA(240, 100%, 50%, 0.25)")[0], "#0000FF40");
        let tiny = convert("rgba(144, 167, 195, 1e-40)");
        assert_eq!(parse_color_literal(&tiny[2]).unwrap()[3], 1e-40);
        assert_eq!(parse_color_literal("hsl(NaN, 100%, 50%)"), None);
        assert_eq!(parse_color_literal("hsla(0, 110%, 0%, 0.5)"), None);
        assert_eq!(parse_color_literal("hsl(0, 100, 0)"), None);
        for alpha in 0u8..=255 {
            let original = format!("#ABCDEF{alpha:02X}");
            let [hex, rgb, hsl] = convert(&original);
            assert_eq!(convert(&hsl)[0], hex);
            assert_eq!(parse_color_literal(&hex), parse_color_literal(&original));
            assert_eq!(parse_color_literal(&rgb), parse_color_literal(&original));
        }
    }

    #[test]
    fn parses_hex_and_rgb_color_literals_for_clipboard_swatches() {
        assert_eq!(parse_color_literal("#fff"), Some([1.0, 1.0, 1.0, 1.0]));
        assert_eq!(
            parse_color_literal(" #00ff80 "),
            Some([0.0, 1.0, 128.0 / 255.0, 1.0])
        );
        let rgba = parse_color_literal("#3b82f680").unwrap();
        assert!((rgba[0] - 59.0 / 255.0).abs() < 1e-6);
        assert!((rgba[3] - 128.0 / 255.0).abs() < 1e-6);
        assert_eq!(
            parse_color_literal("RGB(255, 0, 128)"),
            Some([1.0, 0.0, 128.0 / 255.0, 1.0])
        );
        assert_eq!(
            parse_color_literal("rgba(0, 128, 255, 0.5)"),
            Some([0.0, 128.0 / 255.0, 1.0, 0.5])
        );
        assert_eq!(parse_color_literal("#12345"), None);
        assert_eq!(parse_color_literal("color: #ffffff"), None);
        assert_eq!(parse_color_literal("rgb(300, 0, 0)"), None);
        assert_eq!(parse_color_literal("rgba(0, 0, 0, 1.5)"), None);
    }

    #[test]
    fn detail_preserves_lines_and_bounds_untrusted_text() {
        assert_eq!(
            detail_text("fn main() {\n\tgo();\n}\r\u{202e}\0", false),
            "fn main() {\n go();\n}"
        );
        let long = detail_text(&"界".repeat(700), false);
        assert_eq!(long.chars().count(), 512);
        assert!(long.ends_with('…'));
        assert_eq!(detail_text(&"a".repeat(511), false).len(), 511);
    }
}
