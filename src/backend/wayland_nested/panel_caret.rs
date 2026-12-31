//! Keep both exact states of a blinking caret, including any overlapping
//! glyphs and translucent controls. Only two consecutive paints for the same
//! sheet can supply this patch. Replacing the sheet retires it automatically.
use super::{Instant, MemoryRenderBuffer, Pixmap, Rectangle, Sheet, panel_text};
use smithay::utils::Buffer;
use std::convert::Infallible;

pub(super) struct CaretPatch {
    area: Rectangle<i32, Buffer>,
    bytes: Vec<u8>,
}

impl Sheet {
    /// Return false until both phases have been painted. A delayed frame
    /// may skip a whole cycle without changing any displayed pixels.
    pub(super) fn advance_caret(
        &mut self,
        clock: &mut panel_text::CaretClock,
        now: Instant,
    ) -> bool {
        let Some(patch) = &mut self.caret_patch else {
            return false;
        };
        let lit = clock.paint(true, now);
        if self.caret_lit != lit {
            let Ok(()) = self.buffer.render().draw::<_, Infallible>(|data| {
                patch.flip(data, self.pixels.w as usize * 4);
                Ok(vec![patch.area])
            });
            self.caret_lit = lit;
        }
        true
    }
}

impl CaretPatch {
    pub(super) fn capture(
        previous: Option<&mut Sheet>,
        frame: &Pixmap,
        lit: bool,
    ) -> Option<(MemoryRenderBuffer, Self)> {
        let sheet = previous.filter(|s| {
            s.caret_lit != lit
                && s.pixels.w == frame.width() as i32
                && s.pixels.h == frame.height() as i32
        })?;
        let mut patch = None;
        let Ok(()) = sheet.buffer.render().draw::<_, Infallible>(|data| {
            let Some(mut strip) = Self::between(data, frame) else {
                return Ok(Vec::new());
            };
            // Swap in the newly painted phase now. The buffer keeps its
            // texture identity and the strip holds the old pixels for the
            // next phase, including overlapping glyphs.
            strip.flip(data, frame.width() as usize * 4);
            let area = strip.area;
            patch = Some(strip);
            Ok(vec![area])
        });
        patch.map(|strip| (sheet.buffer.clone(), strip))
    }

    fn between(previous: &[u8], frame: &Pixmap) -> Option<Self> {
        let stride = frame.width() as usize * 4;
        let old = previous.chunks_exact(stride);
        let new = frame.data().chunks_exact(stride);
        let mut area = None::<Rectangle<i32, Buffer>>;
        for (y, (a, b)) in old.zip(new).enumerate() {
            if a == b {
                continue;
            }
            let mut pixels = a.chunks_exact(4).zip(b.chunks_exact(4));
            let start = pixels.clone().position(|(old, new)| old != new)?;
            let end = pixels.rposition(|(old, new)| old != new)?;
            let line = Rectangle::new(
                (start as i32, y as i32).into(),
                ((end - start + 1) as i32, 1).into(),
            );
            area = Some(area.map_or(line, |r| r.merge(line)));
        }
        let area = area?;
        // At fractional output scales texels immediately next to the
        // changed ones may be sampled by the same bilinear filter.
        let area = Rectangle::<i32, Buffer>::new(
            (area.loc.x - 1, area.loc.y - 1).into(),
            (area.size.w + 2, area.size.h + 2).into(),
        )
        .intersection(Rectangle::from_size(
            (frame.width() as i32, frame.height() as i32).into(),
        ))?;
        let width = area.size.w as usize * 4;
        let height = area.size.h as usize;
        // Unusually large text and non-local changes use the ordinary path.
        if width * height > 8192 {
            return None;
        }
        let x = area.loc.x as usize * 4;
        let mut bytes = Vec::with_capacity(width * height);
        for row in frame
            .data()
            .chunks_exact(stride)
            .skip(area.loc.y as usize)
            .take(height)
        {
            bytes.extend_from_slice(&row[x..x + width]);
        }
        Some(Self { area, bytes })
    }

    fn flip(&mut self, data: &mut [u8], stride: usize) {
        let width = self.area.size.w as usize * 4;
        let x = self.area.loc.x as usize * 4;
        let rows = data.chunks_exact_mut(stride).skip(self.area.loc.y as usize);
        for (row, other) in rows.zip(self.bytes.chunks_exact_mut(width)) {
            row[x..x + width].swap_with_slice(other);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{panel, sheet_buffer};
    use super::*;
    use std::time::Duration;
    use tiny_skia::Color;

    #[test]
    fn caret_damage_preserves_glyph_edges_padding_and_alpha() {
        let mut background = Pixmap::new(61, 39).unwrap();
        background.fill(Color::from_rgba8(110, 65, 12, 180));
        let mut lit = background.clone();
        let stride = 61 * 4;
        for y in 4..37 {
            let x = if y == 4 { 58 } else { 59 };
            lit.data_mut()[y * stride + 4 * x] = 124;
        }
        // The bottom-right pixel differs only in alpha.
        lit.data_mut()[stride * 39 - 1] = 181;
        let mut strip = CaretPatch::between(background.data(), &lit).unwrap();
        assert_eq!(strip.area, Rectangle::new((57, 3).into(), (4, 36).into()));
        assert_eq!(strip.bytes.len(), 4 * 36 * 4);
        let mut pixels = background.clone();
        for expected in [&lit, &background, &lit] {
            strip.flip(pixels.data_mut(), stride);
            assert!(pixels.data() == expected.data());
        }
        assert!(CaretPatch::between(lit.data(), &lit).is_none());
        lit.fill(Color::BLACK);
        assert!(CaretPatch::between(background.data(), &lit).is_none());
    }

    #[test]
    fn caret_blinks_only_after_two_same_size_opposite_phases() {
        let mut lit = Pixmap::new(11, 24).unwrap();
        let dark = lit.clone();
        lit.fill(Color::WHITE);
        let mut sheet = Sheet {
            caret_lit: true,
            caret_patch: None,
            buffer: sheet_buffer(&lit),
            pixels: (11, 24).into(),
            origin: [0.; 2],
            card: [0.; 4],
            hit: None,
            switcher: None,
            workspace: None,
            preview: None,
        };
        let mut clock = panel_text::CaretClock::default();
        let start = Instant::now();
        let period = Duration::from_millis(panel::QUERY_CARET_MS as u64);
        assert!(clock.paint(true, start));
        assert!(!sheet.advance_caret(&mut clock, start + period));
        assert!(clock.due(start + period));
        let resized = Pixmap::new(24, 11).unwrap();
        assert!(CaretPatch::capture(Some(&mut sheet), &resized, false).is_none());
        assert!(CaretPatch::capture(Some(&mut sheet), &dark, true).is_none());
        assert!(!clock.paint(true, start + period));
        let (buffer, patch) = CaretPatch::capture(Some(&mut sheet), &dark, false).unwrap();
        let Ok(()) = sheet.buffer.render().draw::<_, Infallible>(|data| {
            assert!(data == dark.data());
            Ok(Vec::new())
        });
        sheet.buffer = buffer;
        sheet.caret_patch = Some(patch);
        sheet.caret_lit = false;
        // A delayed submit skipped the next visible phase.
        for (step, expected) in [(3, &dark), (4, &lit), (5, &dark)] {
            let now = start + period * step;
            assert!(sheet.advance_caret(&mut clock, now));
            assert!(!clock.due(now));
            let Ok(()) = sheet.buffer.render().draw::<_, Infallible>(|data| {
                assert!(data == expected.data());
                Ok(Vec::new())
            });
        }
    }
}
