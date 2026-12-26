//! Resolve a user-perceived character as one glyph when the chosen font
//! provides a ligature. Keep ordinary text on the existing metrics path.

use super::{
    FallbackRequest, Font, FontArc, FontLookupBudget, GlyphId, GlyphSource, fallback_glyph,
    fallback_match, font_for_source, glyph_for_char,
};
use rustybuzz::ttf_parser::{RawFace, Tag};
use std::collections::HashMap;
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;

const MAX_CLUSTER_BYTES: usize = 128;
const MAX_SHAPES_PER_TEXT: usize = 64;

/// Protected text wraps on a hard limit too. Only a single pathological
/// cluster can require a break before its end.
pub(super) fn for_wrapping<'a>(text: &'a str, mut emit: impl FnMut(&'a str, usize)) {
    if text.is_ascii() {
        for i in 0..text.len() {
            emit(&text[i..i + 1], 1);
        }
    } else {
        for mut unit in text.graphemes(true) {
            while unit.len() > 256
                && let Some((at, _)) = unit.char_indices().nth(256)
            {
                emit(&unit[..at], 256);
                unit = &unit[at..];
            }
            emit(unit, unit.chars().count());
        }
    }
}

/// Cache borrows the current text only. Repeated emoji, flags and decomposed
/// accents share one shaping pass without retaining queries across frames.
#[derive(Default)]
pub(super) struct Shapes<'a> {
    resolved: HashMap<&'a str, Option<(GlyphSource, GlyphId)>>,
}

impl<'a> Shapes<'a> {
    pub(super) fn glyphs(
        &mut self,
        cluster: &'a str,
        primary: &FontArc,
        budget: &mut FontLookupBudget,
        mut emit: impl FnMut((GlyphSource, GlyphId)),
    ) {
        if let Some(glyph) = self.resolve(cluster, primary, budget) {
            emit(glyph);
        } else {
            for ch in cluster.chars().filter(|&ch| !format_char(ch)) {
                emit(glyph_for_char(primary, ch, budget));
            }
        }
    }

    fn resolve(
        &mut self,
        cluster: &'a str,
        primary: &FontArc,
        budget: &mut FontLookupBudget,
    ) -> Option<(GlyphSource, GlyphId)> {
        let first = cluster.chars().next()?;
        if first.len_utf8() == cluster.len() || cluster.len() > MAX_CLUSTER_BYTES {
            return None;
        }
        if let Some(result) = self.resolved.get(cluster) {
            return *result;
        }
        if self.resolved.len() >= MAX_SHAPES_PER_TEXT {
            return None;
        }
        let result = ligature(primary, first, cluster, budget);
        self.resolved.insert(cluster, result);
        result
    }
}

fn ligature(
    primary: &FontArc,
    first: char,
    cluster: &str,
    budget: &mut FontLookupBudget,
) -> Option<(GlyphSource, GlyphId)> {
    // Respect the configured face whenever it can render the entire unit.
    if primary.glyph_id(first).0 != 0
        && let Some(id) = single_glyph(primary, cluster)
    {
        return Some((GlyphSource::Primary, id));
    }
    // A symbol font can cover the first regional indicator or modifier
    // while lacking the flag or skin-tone combination. Prefer a color face
    // for the whole sequence regardless of font discovery order.
    if emoji_sequence(cluster)
        && let Some((index, font)) =
            fallback_match(FallbackRequest::ColorBitmap, budget, bitmap_font)
        && let Some(id) = single_glyph(&font, cluster)
        && matches!(
            font.glyph_raster_image2(id, u16::MAX)
                .map(|strike| strike.format),
            Some(ab_glyph::GlyphImageFormat::Png)
        )
    {
        return Some((GlyphSource::Fallback(index), id));
    }
    // Ask for a missing visible component, not a joiner or variation
    // selector. For an explicit emoji presentation try the base character.
    let anchor = cluster
        .chars()
        .find(|&ch| !format_char(ch) && primary.glyph_id(ch).0 == 0)
        .or_else(|| cluster.contains('\u{fe0f}').then_some(first))?;
    let (index, _) = fallback_glyph(anchor, budget)?;
    let source = GlyphSource::Fallback(index);
    let font = font_for_source(primary, source)?;
    Some((source, single_glyph(&font, cluster)?))
}

fn emoji_sequence(cluster: &str) -> bool {
    let mut chars = cluster.chars();
    chars.next().is_some_and(char::is_emoji_char)
        && !chars.as_str().is_empty()
        && chars.all(char::is_emoji_char_or_emoji_component)
}

fn bitmap_font(font: &FontArc) -> Option<FontArc> {
    let face = RawFace::parse(font.font_data(), 0).ok()?;
    [b"CBDT", b"sbix"]
        .into_iter()
        .any(|tag| face.table(Tag::from_bytes(tag)).is_some())
        .then(|| font.clone())
}

fn format_char(ch: char) -> bool {
    matches!(ch, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0020}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
}

fn single_glyph(font: &FontArc, cluster: &str) -> Option<GlyphId> {
    // FontArc::try_from_vec and this shaper both use face zero.
    let face = rustybuzz::Face::from_slice(font.font_data(), 0)?;
    let mut buffer = rustybuzz::UnicodeBuffer::new();
    buffer.push_str(cluster);
    buffer.guess_segment_properties();
    let shaped = rustybuzz::shape(&face, &[], buffer);
    let [glyph] = shaped.glyph_infos() else {
        return None;
    };
    let id = GlyphId(u16::try_from(glyph.glyph_id).ok()?);
    (id.0 != 0).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::super::{TEXT_PAD, load_ui_font, measure_ui_text_width};
    use super::*;
    use ab_glyph::ScaleFont;

    #[test]
    fn flag_modifier_and_presentation_sequences_request_full_emoji_coverage() {
        for text in ["🇨🇳", "👍🏽", "👩🏽‍💻", "❤️", "1️⃣", "👨‍👩‍👧‍👦"]
        {
            assert!(emoji_sequence(text), "{text}");
        }
        for text in ["A", "1", "1\u{301}", "❤\u{fe0e}", "葛\u{e0100}", "e\u{301}"] {
            assert!(!emoji_sequence(text), "{text}");
        }
    }

    #[test]
    fn a_supported_cluster_uses_one_configured_glyph_and_one_advance() {
        for (desc, cluster) in [
            ("DejaVu Sans 11", "e\u{301}"),
            ("Noto Color Emoji 11", "👩🏽‍💻"),
            ("Noto Color Emoji 11", "🇨🇳"),
        ] {
            let Some(font) = load_ui_font(desc) else {
                continue;
            };
            let Some(id) = single_glyph(&font, cluster) else {
                continue;
            };
            let mut shapes = Shapes::default();
            let mut budget = FontLookupBudget::new();
            let remaining = budget.remaining;
            for _ in 0..2 {
                let mut glyphs = Vec::new();
                shapes.glyphs(cluster, &font, &mut budget, |pair| glyphs.push(pair));
                assert_eq!(glyphs, [(GlyphSource::Primary, id)]);
            }
            assert_eq!(shapes.resolved.len(), 1);
            assert_eq!(budget.remaining, remaining);
            assert_eq!(
                measure_ui_text_width(cluster, desc, 18.),
                font.as_scaled(18.).h_advance(id).ceil() as u32 + TEXT_PAD * 2
            );
        }
    }
}
