//! Single-line search and lock fields. Only editable, non-secret queries
//! publish insertion points. Positions use logical pixels from the icon origin.
use super::{Bitmap, font};
use crate::backend::api::SystemUiOverlay;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_WIDTH: u32 = 4096;

/// Only wake a settled panel at the next caret transition. Timing starts
/// on the first frame after an edit, so the new position is always visible.
/// An unrelated repaint keeps the original phase. No query text is retained.
#[derive(Default)]
pub(crate) struct CaretClock {
    cycle: Option<(Instant, Instant)>,
}

impl CaretClock {
    pub(crate) fn reset_on_edit(
        &mut self,
        old: Option<&SystemUiOverlay>,
        new: Option<&SystemUiOverlay>,
    ) {
        if old.zip(new).is_none_or(|(a, b)| {
            a.query != b.query
                || a.query_cursor != b.query_cursor
                || a.query_selected != b.query_selected
                || a.query_prompt != b.query_prompt
                || a.password_prompt != b.password_prompt
                || a.preview_focus != b.preview_focus
                || a.hub_search_active != b.hub_search_active
                || a.locked != b.locked
        }) {
            self.cycle = None;
        }
    }

    pub(crate) fn paint(&mut self, blinking: bool, now: Instant) -> bool {
        if !blinking {
            self.cycle = None;
            return true;
        }
        let start = self.cycle.map_or(now, |(start, _)| start);
        let elapsed = now.saturating_duration_since(start).as_millis();
        let period = super::panel::QUERY_CARET_MS;
        let next = (elapsed / period + 1) * period;
        self.cycle = Some((start, start + Duration::from_millis(next as u64)));
        super::panel::query_caret_visible(elapsed, false)
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        self.next_wakeup(now) == Some(Duration::ZERO)
    }

    pub(crate) fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.cycle
            .map(|(_, next)| next.saturating_duration_since(now))
    }
}

/// Keep only positions for the displayed slice, never a copy of the text.
/// Cursor and selection motion inside that slice reuse its existing texture.
#[derive(Clone, Default)]
pub(crate) struct QueryLayout {
    stops: Arc<[(usize, f32)]>,
    size: f32,
    scale: f32,
    max_width: u32,
}

impl QueryLayout {
    fn caret(overlay: &SystemUiOverlay) -> usize {
        overlay.query_cursor.map_or_else(
            || overlay.query.as_ref().map_or(0, String::len),
            |cursor| cursor.caret,
        )
    }

    /// Choose the nearest *displayed* caret, never a byte inside a
    /// cluster. The icon and continuation marks clamp to the nearest end.
    pub(crate) fn nearest(&self, x: f32) -> Option<usize> {
        if !x.is_finite() {
            return None;
        }
        let index = self.stops.partition_point(|&(_, stop)| stop < x);
        let right = self.stops.get(index).or_else(|| self.stops.last())?;
        let left = self.stops.get(index.saturating_sub(1))?;
        Some(if x - left.1 < right.1 - x {
            left.0
        } else {
            right.0
        })
    }

    pub(crate) fn needs_scroll(&self, overlay: &SystemUiOverlay) -> bool {
        let (Some(first), Some(last)) = (self.stops.first(), self.stops.last()) else {
            return false;
        };
        !overlay.query_selected && !(first.0..=last.0).contains(&Self::caret(overlay))
    }

    /// Clamp a selection extending past the visible text at its first or
    /// last character, keeping both continuation marks out of the highlight.
    pub(super) fn x(&self, byte: usize) -> Option<f32> {
        let slot = self.stops.partition_point(|&(i, _)| i < byte);
        self.stops
            .get(slot)
            .or_else(|| self.stops.last())
            .map(|&(_, x)| x)
    }

    pub(super) fn scroll(&mut self, overlay: &SystemUiOverlay) -> Option<Bitmap> {
        if !self.needs_scroll(overlay) {
            return None;
        }
        let config = crate::config::CONFIG.load();
        Some(self.rasterize(
            overlay,
            config.system_ui_font(),
            self.size,
            self.scale,
            self.max_width,
            super::ui_theme::palette().query_ink,
        ))
    }

    pub(super) fn rasterize(
        &mut self,
        overlay: &SystemUiOverlay,
        description: &str,
        size: f32,
        scale: f32,
        max_width: u32,
        ink: [u8; 4],
    ) -> Bitmap {
        let query = overlay.query.as_deref().unwrap_or_default();
        let password = overlay.password_prompt.is_some();
        *self = Self::default();
        // Keep the original tail fitter for read-only captions, masked input
        // and out-of-contract data. Shell searches are capped at 256 scalars.
        if overlay.locked
            || password
            || overlay.query_prompt.is_none()
            || query.is_empty()
            || query.len() > 1024
            || query.chars().any(char::is_control)
            || max_width == 0
            || !scale.is_finite()
            || !(1.0..=4.0).contains(&scale)
        {
            return field(query, description, size, scale, max_width, ink, password);
        }
        self.size = pixel_size(size);
        self.scale = scale;
        self.max_width = max_width.min(MAX_WIDTH);
        // On a magnified or very narrow output, give up the decorative
        // magnifier before losing the clear control or the editable text.
        let mut slot = icon_slot(self.size, self.max_width);
        if self.max_width.saturating_sub(slot) < text_reserve(self.size) {
            slot = 0;
        }
        let available = self.max_width.saturating_sub(slot) as f32;
        let mut stops = font::ui_caret_stops(query, description, self.size, scale);
        let mut display = std::borrow::Cow::Borrowed(query);
        let (Some(first), Some(last)) = (stops.first(), stops.last()) else {
            return field(query, description, size, scale, max_width, ink, false);
        };
        let pad = first.1;
        let width = last.1 + pad;
        let clipped = width.ceil() > available;
        if clipped {
            // Center an off-screen caret, biasing toward the ends when
            // needed. A single over-wide cluster is never sliced in half.
            let dot = font::ui_caret_stops("…", description, self.size, scale)
                .last()
                .map_or(0., |&(_, x)| (x + pad).ceil());
            let caret = Self::caret(overlay).min(query.len());
            let center = stops
                .partition_point(|&(i, _)| i < caret)
                .min(stops.len() - 1);
            let at_edge = center == 0 || center == stops.len() - 1;
            let marks = if at_edge { dot } else { 2. * dot };
            let fit = |marks: f32| {
                let budget = (available - marks - 2. * pad).max(0.);
                let left = (stops[center].1 - pad - budget / 2.)
                    .clamp(0., (width - 2. * pad - budget).max(0.));
                let mut start = stops.partition_point(|&(_, x)| x < left + pad).min(center);
                let max_x = stops[start].1 + budget;
                let end = stops
                    .partition_point(|&(_, x)| x <= max_x)
                    .saturating_sub(1)
                    .max(center);
                if start == end && start > 0 && stops[end].1 - stops[start - 1].1 <= budget {
                    start -= 1;
                }
                (start, end)
            };
            let (mut start, mut end) = fit(marks);
            // An ellipsis on each side of an otherwise blank input gives
            // no indication of the letter being edited. In that case fit
            // the text first and spend only the remainder on ellipses.
            if start == end {
                (start, end) = fit(0.);
            }
            let spare = available - (stops[end].1 - stops[start].1);
            let (start, end) = (stops[start].0, stops[end].0);
            let prefix = if start > 0 && spare >= dot { "…" } else { "" };
            let suffix =
                if end < query.len() && spare >= dot * if prefix.is_empty() { 1. } else { 2. } {
                    "…"
                } else {
                    ""
                };
            let fitted = format!("{prefix}{}{suffix}", &query[start..end]);
            // Re-resolve the bounded visible string so the boundary kerning
            // next to an ellipsis agrees with the actual rendered glyphs.
            stops = font::ui_caret_stops(&fitted, description, self.size, scale)
                .into_iter()
                .filter_map(|(i, x)| {
                    let byte = i.checked_sub(prefix.len())? + start;
                    (byte <= end).then_some((byte, x))
                })
                .collect();
            display = std::borrow::Cow::Owned(fitted);
        }
        let offset = (slot as f32 * scale).ceil() / scale;
        for (_, x) in &mut stops {
            *x = (*x + offset).min(self.max_width as f32);
        }
        self.stops = stops.into();
        draw(
            &display,
            description,
            self.size,
            self.scale,
            self.max_width,
            ink,
            Field::Editable { slot, clipped },
        )
    }
}

/// The workspace grid already reserves one title band. Keep the count
/// pinned to its far side while the query scrolls to its newest character.
pub(super) fn workspace_header(
    query: &str,
    count: &str,
    description: &str,
    size: f32,
    scale: f32,
    width: u32,
) -> Option<Bitmap> {
    let ui = super::ui_theme::palette();
    let size = size.min(22.);
    let right_size = (size * 0.82).max(12.);
    let width = width.min(MAX_WIDTH);
    let count = if font::measure_ui_text_width(count, description, right_size) > width / 2 {
        count.split_whitespace().next().unwrap_or_default()
    } else {
        count
    };
    let badge = font::render_ui_rows(count, description, right_size, scale, ui.hint_ink, 0.);
    let free = width.saturating_sub((badge.1 as f32 / scale).ceil() as u32);
    let text = if query.is_empty() {
        "Find a window or application".into()
    } else {
        format!("{query}│")
    };
    let field = raster(
        &text,
        description,
        size,
        scale,
        free.saturating_sub(12),
        ui.panel_title_ink,
    );
    let height = field.2.max(badge.2) as f32 / scale;
    let mut surface = super::surface::Surface::new(width as f32, height, description, scale)?;
    surface.put(field, 0., height * 0.5);
    surface.put(badge, free as f32, height * 0.5);
    Some(surface.image)
}

fn pixel_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(1.0, 128.0)
    } else {
        16.0
    }
}

/// Keep two ems for editing before reserving optional controls. This
/// depends on the configured font size, never the currently visible slice.
pub(super) fn text_reserve(size: f32) -> u32 {
    (pixel_size(size) * 2.).ceil() as u32
}

/// Logical advance including the clear gap after the magnifying glass.
pub(super) fn icon_slot(size: f32, max_width: u32) -> u32 {
    ((pixel_size(size) * 1.25).ceil() as u32)
        .min(max_width)
        .min(MAX_WIDTH)
}

pub(super) fn raster(
    query: &str,
    description: &str,
    size: f32,
    scale: f32,
    max_width: u32,
    ink: [u8; 4],
) -> Bitmap {
    field(query, description, size, scale, max_width, ink, false)
}

pub(super) fn field(
    query: &str,
    description: &str,
    size: f32,
    scale: f32,
    max_width: u32,
    ink: [u8; 4],
    password: bool,
) -> Bitmap {
    let size = pixel_size(size);
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let max_width = max_width.min(MAX_WIDTH);
    if max_width == 0 {
        return (Vec::new(), 0, 0);
    }
    let slot = icon_slot(size, max_width);
    // Bound the input independently of the font fitter, retaining the caret end.
    let mut start = query.len().saturating_sub(16 * 1024);
    while !query.is_char_boundary(start) {
        start += 1;
    }
    let cleaned: String = query[start..]
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let fitted =
        font::fit_ui_text_tail(&cleaned, description, size, max_width.saturating_sub(slot));
    draw(
        &fitted,
        description,
        size,
        scale,
        max_width,
        ink,
        if password {
            Field::Password
        } else {
            Field::Search
        },
    )
}

enum Field {
    Search,
    Editable { slot: u32, clipped: bool },
    Password,
}

fn draw(
    fitted: &str,
    description: &str,
    size: f32,
    scale: f32,
    max_width: u32,
    ink: [u8; 4],
    field: Field,
) -> Bitmap {
    let slot = match field {
        Field::Editable { slot, .. } => slot,
        _ => icon_slot(size, max_width),
    };
    let (text, tw, th) = if fitted.is_empty() {
        (Vec::new(), 0, 0)
    } else {
        font::render_ui_rows(fitted, description, size, scale, ink, 0.0)
    };
    let offset = (slot as f32 * scale).ceil() as u32;
    // A clipped line occupies a stable viewport even when the new slice
    // starts with a wider glyph. Its clear button and row hits stay put.
    let limit = (max_width as f32 * scale).ceil() as u32;
    let width = match field {
        Field::Editable { clipped: true, .. } => limit,
        _ => offset.saturating_add(tw).min(limit),
    };
    let password = matches!(field, Field::Password);
    let height = th.max((size * 1.35 * scale).ceil() as u32).min(1024);
    let mut pixels = vec![0; width as usize * height as usize * 4];
    let diameter = (size * 0.8).min(slot as f32).max(1.0);
    let cx = diameter * 0.40;
    let cy = height as f32 / scale * 0.5 - diameter * 0.10;
    let radius = diameter * 0.29;
    let stroke = (size * 0.085).max(1.15);
    let a = [cx + radius * 0.68, cy + radius * 0.68];
    let b = [cx + diameter * 0.48, cy + diameter * 0.48];
    let v = [b[0] - a[0], b[1] - a[1]];
    let length2 = v[0] * v[0] + v[1] * v[1];
    for y in 0..height {
        for x in 0..offset.min(width) {
            let px = (x as f32 + 0.5) / scale;
            let py = (y as f32 + 0.5) / scale;
            // Signed distance in logical pixels. The lock and magnifier share
            // the same advance, so the placeholder and caret stay aligned.
            let distance = if password {
                let dx = (px - diameter * 0.5).abs();
                let dy = py - cy;
                let shackle = (dx.hypot((dy + diameter * 0.15).min(0.)) - diameter * 0.23).abs()
                    - stroke * 0.5;
                let body =
                    (dx - diameter * 0.39).max((dy - diameter * 0.27).abs() - diameter * 0.30);
                if dy < 0. { shackle.min(body) } else { body }
            } else {
                let ring = ((px - cx).hypot(py - cy) - radius).abs();
                let t = (((px - a[0]) * v[0] + (py - a[1]) * v[1]) / length2).clamp(0.0, 1.0);
                let handle = (px - a[0] - t * v[0]).hypot(py - a[1] - t * v[1]);
                ring.min(handle) - stroke * 0.5
            };
            let coverage = (0.5 - distance * scale).clamp(0.0, 1.0);
            if coverage > 0.0 {
                let at = ((y * width + x) * 4) as usize;
                pixels[at..at + 3].copy_from_slice(&ink[..3]);
                pixels[at + 3] = (ink[3] as f32 * coverage).round() as u8;
            }
        }
    }
    let copy_width = tw.min(width.saturating_sub(offset));
    let copy_height = th.min(height);
    let top = (height.saturating_sub(th)) / 2;
    for y in 0..copy_height {
        let from = (y * tw * 4) as usize;
        let to = (((y + top) * width + offset) * 4) as usize;
        let bytes = copy_width as usize * 4;
        if bytes > 0 {
            pixels[to..to + bytes].copy_from_slice(&text[from..from + bytes]);
        }
    }
    (pixels, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_caret_owes_one_frame_per_transition_and_restarts_at_an_edit() {
        let start = Instant::now();
        let period = Duration::from_millis(super::super::panel::QUERY_CARET_MS as u64);
        let mut clock = CaretClock::default();
        assert_eq!(clock.next_wakeup(start), None);
        assert!(clock.paint(true, start));
        assert_eq!(clock.next_wakeup(start), Some(period));
        assert!(!clock.due(start + period - Duration::from_nanos(1)));
        assert!(clock.due(start + period));
        assert!(!clock.paint(true, start + period));
        assert_eq!(clock.next_wakeup(start + period), Some(period));
        let old = SystemUiOverlay {
            query: Some("abc".into()),
            ..Default::default()
        };
        let mut new = old.clone();
        new.items.push("Result".into());
        clock.reset_on_edit(Some(&old), Some(&new));
        let now = start + period + Duration::from_millis(6);
        assert!(!clock.paint(true, now));
        assert_eq!(
            clock.next_wakeup(now),
            Some(period - Duration::from_millis(6))
        );
        assert!(clock.paint(true, start + period * 6));
        assert_eq!(clock.next_wakeup(start + period * 6), Some(period));
        new.query_cursor = Some(Default::default());
        clock.reset_on_edit(Some(&old), Some(&new));
        assert_eq!(clock.next_wakeup(now), None);
        assert!(clock.paint(true, now));
        assert!(clock.paint(false, now));
        assert_eq!(clock.next_wakeup(now), None);
        assert!(clock.paint(true, now));
        clock.reset_on_edit(Some(&new), None);
        assert!(!clock.due(now + period * 10));
    }

    #[test]
    fn clipped_selection_keeps_caret_and_hits_on_whole_visible_graphemes() {
        use crate::backend::api::SystemUiQueryCursor;
        use unicode_segmentation::UnicodeSegmentation;
        let query = "中e\u{301}👩🏽‍💻🇨🇳iW ".repeat(12);
        let mut overlay = SystemUiOverlay {
            query_prompt: Some("Search"),
            query: Some(query.clone()),
            ..Default::default()
        };
        let mut line = QueryLayout::default();
        for scale in [1., 1.25, 1.5, 2., 4.] {
            for width in [1, 21, 60, 160] {
                for caret in [0, "中".len(), query.len() / 2, query.len()] {
                    overlay.query_cursor = Some(SystemUiQueryCursor { anchor: 0, caret });
                    let (pixels, w, h) =
                        line.rasterize(&overlay, "Sans", 16., scale, width, [240; 4]);
                    assert_eq!(w, (width as f32 * scale).ceil() as u32);
                    assert_eq!(pixels.len(), (w * h * 4) as usize);
                    assert!(!line.needs_scroll(&overlay));
                    assert!(line.stops.iter().any(|&(i, _)| i == caret));
                    for &(i, x) in line.stops.iter() {
                        assert!(x.is_finite() && (0.0..=width as f32).contains(&x));
                        assert!(
                            i == query.len() || query.grapheme_indices(true).any(|(j, _)| j == i)
                        );
                    }
                    assert_eq!(line.nearest(-1.), Some(line.stops.first().unwrap().0));
                    assert_eq!(
                        line.nearest(width as f32 + 1.),
                        Some(line.stops.last().unwrap().0)
                    );
                    assert_eq!(line.nearest(f32::NAN), None);
                }
            }
        }
    }

    #[test]
    fn narrow_fields_keep_real_letters_and_whitespace_stops_at_large_font_sizes() {
        use crate::backend::api::SystemUiQueryCursor;
        let bitmap_font = "x".repeat(2048);
        let mut line = QueryLayout::default();
        for description in ["Sans", &bitmap_font] {
            for scale in [1., 1.25, 1.5, 2., 4.] {
                for size in [16.0_f32, 35.] {
                    let width = (size * 1.5).ceil() as u32;
                    for ch in ['W', ' '] {
                        let overlay = SystemUiOverlay {
                            query: Some(ch.to_string().repeat(18)),
                            query_prompt: Some("Search"),
                            query_cursor: Some(SystemUiQueryCursor {
                                anchor: 9,
                                caret: 9,
                            }),
                            ..Default::default()
                        };
                        let (pixels, w, h) =
                            line.rasterize(&overlay, description, size, scale, width, [255; 4]);
                        assert_eq!(w, (width as f32 * scale).ceil() as u32);
                        assert_eq!(pixels.len(), (w * h * 4) as usize);
                        assert!(line.stops.len() > 1, "{description} {scale} {size}");
                        assert_eq!(line.nearest(line.x(9).unwrap()), Some(9));
                        assert!(line.stops.iter().all(|&(_, x)| x <= width as f32));
                        if ch == 'W' {
                            assert!(pixels.chunks_exact(4).any(|pixel| pixel[3] != 0));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn noneditable_or_secret_fields_publish_no_character_positions() {
        use crate::backend::api::PasswordPrompt;
        let mut overlay = SystemUiOverlay {
            query: Some("masked".into()),
            query_prompt: Some("Search"),
            ..Default::default()
        };
        let mut line = QueryLayout::default();
        line.rasterize(&overlay, "Sans", 18., 1., 220, [255; 4]);
        assert_eq!(line.nearest(0.), Some(0));
        overlay.password_prompt = Some(PasswordPrompt {
            placeholder: "Password",
            submit: "Join",
        });
        line.rasterize(&overlay, "Sans", 18., 1., 220, [255; 4]);
        assert_eq!(line.nearest(0.), None);
        overlay.password_prompt = None;
        overlay.locked = true;
        line.rasterize(&overlay, "Sans", 18., 1., 220, [255; 4]);
        assert_eq!(line.nearest(0.), None);
        overlay.locked = false;
        overlay.query_prompt = None;
        line.rasterize(&overlay, "Sans", 18., 1., 220, [255; 4]);
        assert_eq!(line.nearest(0.), None);
    }

    #[test]
    fn empty_field_has_a_stable_advance_and_straight_alpha_icon_at_all_scales() {
        for scale in [1.0, 1.5, 2.0, 4.0] {
            let ink = [60, 100, 180, 192];
            let (pixels, w, h) = raster("", "Sans", 16.0, scale, 300, ink);
            assert_eq!(w, (icon_slot(16.0, 300) as f32 * scale).ceil() as u32);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[3] < ink[3]));
            for p in pixels.chunks_exact(4).filter(|p| p[3] > 0) {
                assert_eq!(&p[..3], &ink[..3]);
                assert!(p[3] <= ink[3]);
            }
        }
    }

    #[test]
    fn long_unicode_queries_keep_the_same_visible_tail_without_growing_the_texture() {
        let suffix = "final 搜索 settings";
        let long = format!("{}{}", "prefix ".repeat(4000), suffix);
        for scale in [1.0, 1.5, 2.0, 4.0] {
            let actual = raster(&long, "Sans", 16.0, scale, 160, [32, 64, 128, 255]);
            let bounded = raster(
                &long[long.len() - 16380..],
                "Sans",
                16.0,
                scale,
                160,
                [32, 64, 128, 255],
            );
            assert_eq!(actual, bounded);
            assert!(actual.1 <= (160.0 * scale).ceil() as u32);
            assert!(actual.0.len() <= 160 * 4 * 1024 * 4);
        }
    }

    #[test]
    fn zero_and_narrow_widths_are_bounded_without_font_work() {
        assert_eq!(raster("", "Sans", 16.0, 4.0, 0, [0; 4]), (Vec::new(), 0, 0));
        for width in [1, 2, 7, 20] {
            let (pixels, w, h) = raster("", "Sans", 16.0, 1.5, width, [255; 4]);
            assert!(w <= (width as f32 * 1.5).ceil() as u32);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
        }
        assert!(icon_slot(f32::INFINITY, u32::MAX) <= MAX_WIDTH);
        assert_eq!(icon_slot(16.0, 0), 0);
    }
}
