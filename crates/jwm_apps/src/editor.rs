//! UTF-8 editor shared by the document, search and file-path fields.
mod gutter;
pub(crate) mod markdown;
pub(crate) mod syntax;
use crate::ui::{self, Rect};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use winit::{
    event::KeyEvent,
    keyboard::{Key, ModifiersState, NamedKey},
};

struct Edit {
    start: usize,
    removed: String,
    inserted: String,
}

// At most 48 KiB of positions for an 8 MiB file, even for one long line.
const POSITION_STRIDE: usize = 4096;

// Track both bytes independently and the pairs they form, so a draft
// can gain or lose its last CR, LF, or CRLF without scanning every line.
#[derive(Default)]
struct Newlines {
    cr: usize,
    lf: usize,
    pairs: usize,
}

impl Newlines {
    // A pair can span either edge of a replacement, or both when empty.
    // Count the pair but leave its outside bytes in the unchanged prefix
    // or suffix totals.
    fn count(text: &str, mut after_cr: bool, before_lf: bool) -> Self {
        let mut result = Self::default();
        for byte in text.bytes() {
            match byte {
                b'\r' => result.cr += 1,
                b'\n' => {
                    result.lf += 1;
                    result.pairs += usize::from(after_cr);
                }
                _ => (),
            }
            after_cr = byte == b'\r';
        }
        result.pairs += usize::from(after_cr && before_lf);
        result
    }

    fn label(&self) -> &'static str {
        match (self.cr, self.lf, self.pairs) {
            (0, 0, 0) => "无换行",
            (0, _, 0) => "LF",
            (_, 0, 0) => "CR",
            (cr, lf, pairs) if cr == pairs && lf == pairs => "CRLF",
            _ => "混合换行",
        }
    }
}

#[derive(Default)]
struct Metrics {
    revision: u64,
    position: Option<(usize, (usize, usize))>,
    checkpoints: Vec<(usize, (usize, usize))>,
    newlines: Option<Newlines>,
}

impl Metrics {
    fn for_revision(&mut self, revision: u64) -> &mut Self {
        if self.revision != revision {
            *self = Self {
                revision,
                ..Self::default()
            };
        }
        self
    }

    fn position(&mut self, text: &str, end: usize) -> (usize, usize) {
        if let Some((offset, position)) = self.position
            && offset == end
        {
            return position;
        }
        let points = &mut self.checkpoints;
        let count = points.partition_point(|&(offset, _)| offset <= end);
        let (mut start, mut position) = points[..count].last().copied().unwrap_or((0, (1, 1)));
        // A complete line resets the column. Count only its line break, and
        // checkpoint on a new line instead of segmenting the previous one.
        // Stop at a long line so arbitrary jumps within it also get anchors.
        if count == points.len() && end - start > POSITION_STRIDE {
            let mut line = position.0;
            let bytes = text.as_bytes();
            let origin = start;
            for i in origin..end {
                if i - start >= 2 * POSITION_STRIDE {
                    break;
                }
                if bytes[i] == b'\n' || bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n') {
                    line += 1;
                    if i + 1 - start >= POSITION_STRIDE {
                        start = i + 1;
                        position = (line, 1);
                        points.push((start, position));
                    }
                }
            }
        }
        let mut next = points.last().map_or(0, |&(offset, _)| offset) + POSITION_STRIDE;
        let mut advance = |i, newline| {
            // Only the start of a grapheme is safe to reuse. The cursor
            // might truncate a cluster immediately after its first scalar.
            if start + i >= next {
                points.push((start + i, position));
                next = start + i + POSITION_STRIDE;
            }
            if newline {
                position = (position.0 + 1, 1);
            } else {
                position.1 += 1;
            }
        };
        let tail = &text[start..end];
        if tail.is_ascii() {
            // CRLF is the only multi-byte grapheme in ASCII.
            for (i, byte) in tail.bytes().enumerate() {
                if byte != b'\n' || i == 0 || tail.as_bytes()[i - 1] != b'\r' {
                    advance(i, matches!(byte, b'\r' | b'\n'));
                }
            }
        } else {
            for (i, grapheme) in tail.grapheme_indices(true) {
                advance(i, matches!(grapheme, "\n" | "\r\n" | "\r"));
            }
        }
        self.position = Some((end, position));
        position
    }

    fn edited(&mut self, text: &str, range: Range<usize>, inserted: &str) {
        self.revision += 1;
        self.position = None;
        // Inserting a combining mark at a checkpoint can merge it into
        // the previous grapheme. Keep only the strictly earlier prefix.
        let keep = self.checkpoints.partition_point(|&(i, _)| i < range.start);
        self.checkpoints.truncate(keep);
        if let Some(counts) = &mut self.newlines {
            // After a large replacement, recounting what remains is no
            // more work than scanning both the removed and inserted text.
            if range.len() >= text.len() - range.len() {
                self.newlines = None;
                return;
            }
            let after_cr = text[..range.start].ends_with('\r');
            let before_lf = text[range.end..].starts_with('\n');
            let old = Newlines::count(&text[range], after_cr, before_lf);
            let new = Newlines::count(inserted, after_cr, before_lf);
            counts.cr = counts.cr - old.cr + new.cr;
            counts.lf = counts.lf - old.lf + new.lf;
            counts.pairs = counts.pairs - old.pairs + new.pairs;
        }
    }
}
#[derive(PartialEq)]
struct LayoutKey {
    revision: u64,
    rendering: ui::TextLayoutKey,
    monospace: bool,
    language: Option<&'static str>,
    syntax_palette: Option<[u64; 12]>,
    numbered: bool,
}

#[derive(Default)]
pub(crate) struct Editor {
    pub text: String,
    pub cursor: usize,
    pub anchor: usize,
    pub revision: u64,
    pub scroll: f64,
    horizontal: f64,
    pub preedit: String,
    pub highlight_selection: bool,
    pub monospace: bool,
    language: Option<&'static str>,
    metrics: Box<Metrics>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    layout: Option<pango::Layout>,
    gutter: Option<gutter::Gutter>,
    layout_key: Option<LayoutKey>,
    area: Rect,
    reveal: bool,
    caret_offscreen: bool,
}
impl Editor {
    pub fn new(text: String) -> Self {
        Self {
            text,
            reveal: true,
            ..Self::default()
        }
    }
    pub fn toggle_monospace(&mut self) {
        self.monospace = !self.monospace;
        self.layout = None;
        self.horizontal = 0.;
        self.reveal = true;
    }
    /// Select lexical accents without changing text, history, caret or IME state.
    pub(crate) fn set_language(&mut self, language: Option<&'static str>) {
        if self.language != language {
            self.language = language;
            self.layout = None;
            self.layout_key = None;
        }
    }
    /// Logical lines, not visual wraps; one-based extended grapheme columns.
    /// Tabs count as one column. CRLF is a single line break.
    pub fn position(&mut self) -> (usize, usize) {
        let end = self.before_crlf(self.cursor);
        self.metrics
            .for_revision(self.revision)
            .position(&self.text, end)
    }
    /// Restore a logical caret in changed text, clamping at line/document end.
    pub fn move_to_position(&mut self, line: usize, column: usize) {
        let (mut row, mut col) = (1, 1);
        let mut target = self.text.len();
        for (offset, grapheme) in self.text.grapheme_indices(true) {
            let newline = matches!(grapheme, "\n" | "\r\n" | "\r");
            if row == line && (col >= column || newline) {
                target = offset;
                break;
            }
            if newline {
                row += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        self.select(target..target);
    }
    pub fn line_endings(&mut self) -> &'static str {
        self.metrics
            .for_revision(self.revision)
            .newlines
            .get_or_insert_with(|| Newlines::count(&self.text, false, false))
            .label()
    }
    pub fn selection(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }
    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }
    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map(|s| self.cursor + s.len())
            .unwrap_or(self.text.len())
    }
    fn previous_word(&self) -> usize {
        self.text[..self.cursor]
            .split_word_bound_indices()
            .rev()
            .find(|(_, s)| s.chars().any(char::is_alphanumeric))
            .map_or(0, |(i, _)| i)
    }
    fn next_word(&self) -> usize {
        self.text[self.cursor..]
            .split_word_bound_indices()
            .find(|(_, s)| s.chars().any(char::is_alphanumeric))
            .map_or(self.text.len(), |(i, s)| self.cursor + i + s.len())
    }
    fn erase(&mut self, backwards: bool, by_word: bool) {
        if self.selection().is_empty() {
            self.anchor = match (backwards, by_word) {
                (true, true) => self.previous_word(),
                (false, true) => self.next_word(),
                (true, false) => self.previous(),
                (false, false) => self.next(),
            };
        }
        self.insert("");
    }
    fn before_crlf(&self, index: usize) -> usize {
        if index > 0
            && self.text.as_bytes().get(index) == Some(&b'\n')
            && self.text.as_bytes()[index - 1] == b'\r'
        {
            index - 1
        } else {
            index
        }
    }
    fn line_start_at(&self, offset: usize) -> usize {
        let prefix = &self.text[..self.before_crlf(offset)];
        prefix.rfind(['\r', '\n']).map_or(0, |i| i + 1)
    }
    fn line_start(&self) -> usize {
        self.line_start_at(self.cursor)
    }
    fn through_line_break(text: &str) -> usize {
        text.find(['\r', '\n']).map_or(text.len(), |index| {
            let width = if text[index..].starts_with("\r\n") {
                2
            } else {
                1
            };
            index + width
        })
    }
    fn line_end(&self) -> usize {
        let cursor = self.before_crlf(self.cursor);
        self.text[cursor..]
            .find(['\r', '\n'])
            .map_or(self.text.len(), |i| cursor + i)
    }
    pub fn insert(&mut self, text: &str) {
        let range = self.selection();
        if text.is_empty() && range.is_empty() {
            return;
        }
        // Bound undo memory even when editing the largest accepted file.
        let cost: usize = self
            .undo
            .iter()
            .map(|e| e.removed.len() + e.inserted.len())
            .sum();
        if cost > 16 * 1024 * 1024 || self.undo.len() >= 2048 {
            self.undo.drain(..self.undo.len() / 2);
        }
        self.undo.push(Edit {
            start: range.start,
            removed: self.text[range.clone()].into(),
            inserted: text.into(),
        });
        self.redo.clear();
        self.replace(range, text);
    }
    fn replace(&mut self, range: Range<usize>, text: &str) {
        self.metrics
            .for_revision(self.revision)
            .edited(&self.text, range.clone(), text);
        self.text.replace_range(range.clone(), text);
        self.cursor = range.start + text.len();
        self.anchor = self.cursor;
        self.revision += 1;
        self.layout = None;
        self.reveal = true;
    }
    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = range.start;
        self.cursor = range.end;
        self.reveal = true;
    }
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
        self.reveal = true;
    }
    fn undo(&mut self, redo: bool) {
        let edit = if redo {
            self.redo.pop()
        } else {
            self.undo.pop()
        };
        let Some(edit) = edit else {
            return;
        };
        let (old, new) = if redo {
            (&edit.removed, &edit.inserted)
        } else {
            (&edit.inserted, &edit.removed)
        };
        self.replace(edit.start..edit.start + old.len(), new);
        if redo {
            self.undo.push(edit);
        } else {
            self.redo.push(edit);
        }
    }
    fn indent_lines(&mut self, backwards: bool) {
        let selection = self.selection();
        if selection.is_empty() && !backwards {
            self.insert("\t");
            return;
        }
        let start = self.line_start_at(selection.start);
        let last = self.before_crlf(selection.end);
        let end = if !selection.is_empty() && last == self.line_start_at(last) {
            last
        } else {
            last + Self::through_line_break(&self.text[last..])
        };
        let original = &self.text[start..end];
        let mut replacement = String::with_capacity(original.len());
        let mut removed_first = 0;
        let mut remaining = original;
        while !remaining.is_empty() {
            let first = remaining.len() == original.len();
            let (line, tail) = remaining.split_at(Self::through_line_break(remaining));
            remaining = tail;
            if backwards {
                let remove = if line.starts_with('\t') {
                    1
                } else {
                    line.bytes()
                        .take(4)
                        .take_while(|byte| *byte == b' ')
                        .count()
                };
                if first {
                    removed_first = remove;
                }
                replacement.push_str(&line[remove..]);
            } else {
                replacement.push('\t');
                replacement.push_str(line);
            }
        }
        if replacement == original {
            return;
        }
        let reverse = self.cursor < self.anchor;
        let old_cursor = self.cursor;
        let length = replacement.len();
        self.select(start..end);
        self.insert(&replacement); // One transaction, including all selected lines.
        if selection.is_empty() {
            self.cursor = old_cursor.saturating_sub(removed_first).max(start);
            self.anchor = self.cursor;
        } else if reverse {
            self.anchor = start + length;
            self.cursor = start;
        } else {
            self.anchor = start;
            self.cursor = start + length;
        }
    }
    /// Use the line's terminator, or inherit the previous line's at EOF.
    /// Do not rewrite existing mixed line endings or introduce a mixed
    /// ending into a uniform document merely because the user pressed Enter.
    fn local_newline(&self) -> &'static str {
        let selection = self.selection();
        let (before, after) = self.text.split_at(selection.start);
        let previous = before.rfind(['\r', '\n']);
        let newline = match after.find(['\r', '\n']).map(|offset| &after[offset..]) {
            Some(tail) if tail.starts_with("\r\n") => "\r\n",
            Some(tail) if tail.starts_with('\r') => "\r",
            Some(_) => "\n",
            None => match previous.map(|index| &before.as_bytes()[..=index]) {
                Some([.., b'\r', b'\n']) => "\r\n",
                Some([.., b'\r']) => "\r",
                _ => "\n",
            },
        };
        // A bare inserted break must not pair with the other half of a
        // neighboring CRLF when editing a mixed document.
        if (newline == "\n" && before.ends_with('\r'))
            || (newline == "\r" && self.text[selection.end..].starts_with('\n'))
        {
            "\r\n"
        } else {
            newline
        }
    }

    fn insert_newline(&mut self, auto_indent: bool) {
        let newline = self.local_newline();
        if auto_indent {
            let at = self.selection().start;
            let indentation: String = self.text[self.line_start_at(at)..at]
                .chars()
                .take_while(|ch| matches!(ch, ' ' | '\t'))
                .collect();
            self.insert(&format!("{newline}{indentation}"));
        } else {
            self.insert(newline);
        }
    }

    fn code_key(&mut self, key: &Key, mods: ModifiersState, multiline: bool) -> bool {
        if !multiline || !self.monospace || mods.control_key() || mods.alt_key() || mods.super_key()
        {
            return false;
        }
        match key {
            Key::Named(NamedKey::Tab) => self.indent_lines(mods.shift_key()),
            Key::Named(NamedKey::Enter) => self.insert_newline(true),
            _ => return false,
        }
        true
    }
    pub fn key(
        &mut self,
        event: &KeyEvent,
        mods: ModifiersState,
        clipboard: &mut Option<arboard::Clipboard>,
        multiline: bool,
    ) -> Result<(), String> {
        let ctrl = mods.control_key();
        let shift = mods.shift_key();
        if ctrl && let Key::Character(key) = &event.logical_key {
            match key.to_lowercase().as_str() {
                "a" => self.select_all(),
                "c" | "x" => {
                    let range = self.selection();
                    if !range.is_empty() {
                        clipboard
                            .as_mut()
                            .ok_or("剪贴板不可用")?
                            .set_text(self.text[range].to_owned())
                            .map_err(|e| e.to_string())?;
                        if key.eq_ignore_ascii_case("x") {
                            self.insert("");
                        }
                    }
                }
                "v" => {
                    let value = clipboard
                        .as_mut()
                        .ok_or("剪贴板不可用")?
                        .get_text()
                        .map_err(|e| e.to_string())?;
                    if value.contains('\0') {
                        return Err("剪贴板包含空字节，未插入。".into());
                    }
                    self.insert(&if multiline {
                        value.replace("\r\n", "\n")
                    } else {
                        value.replace(['\r', '\n'], "")
                    });
                }
                "z" => self.undo(shift),
                "y" => self.undo(true),
                _ => (),
            }
            return Ok(());
        }
        if self.code_key(&event.logical_key, mods, multiline) {
            return Ok(());
        }
        let destination = match &event.logical_key {
            Key::Named(NamedKey::ArrowLeft) => Some(if !shift && !self.selection().is_empty() {
                self.selection().start
            } else if ctrl {
                self.previous_word()
            } else {
                self.previous()
            }),
            Key::Named(NamedKey::ArrowRight) => Some(if !shift && !self.selection().is_empty() {
                self.selection().end
            } else if ctrl {
                self.next_word()
            } else {
                self.next()
            }),
            Key::Named(NamedKey::Home) => Some(if ctrl { 0 } else { self.line_start() }),
            Key::Named(NamedKey::End) => Some(if ctrl {
                self.text.len()
            } else {
                self.line_end()
            }),
            Key::Named(
                NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::PageUp | NamedKey::PageDown,
            ) if multiline => self.layout.as_ref().map(|layout| {
                let pos = layout.index_to_pos(self.cursor as i32);
                let down = matches!(
                    event.logical_key,
                    Key::Named(NamedKey::ArrowDown | NamedKey::PageDown)
                );
                let page = matches!(
                    event.logical_key,
                    Key::Named(NamedKey::PageUp | NamedKey::PageDown)
                );
                let amount = if page {
                    self.area.h as i32 * pango::SCALE
                } else {
                    pos.height()
                };
                self.index_at(
                    pos.x(),
                    pos.y() + pos.height() / 2 + if down { amount } else { -amount },
                )
            }),
            Key::Named(NamedKey::Backspace) => {
                self.erase(true, ctrl);
                None
            }
            Key::Named(NamedKey::Delete) => {
                self.erase(false, ctrl);
                None
            }
            Key::Named(NamedKey::Enter) if multiline => {
                self.insert_newline(false);
                None
            }
            Key::Named(NamedKey::Tab) if multiline => {
                self.insert("\t");
                None
            }
            _ => {
                if !ctrl
                    && !mods.alt_key()
                    && let Some(text) = &event.text
                {
                    let text: String = text.chars().filter(|c| !c.is_control()).collect();
                    self.insert(&text);
                }
                None
            }
        };
        if let Some(destination) = destination {
            self.cursor = destination;
            if !shift {
                self.anchor = destination;
            }
            self.reveal = true;
        }
        Ok(())
    }
    fn index_at(&self, x: i32, y: i32) -> usize {
        let Some(layout) = &self.layout else {
            return 0;
        };
        if y < 0 {
            return 0;
        }
        if y >= layout.size().1 {
            return self.text.len();
        }
        let (_, index, trailing) = layout.xy_to_index(x, y);
        let index = (index.max(0) as usize).min(self.text.len());
        let count = self.text[index..]
            .chars()
            .take(trailing.max(0) as usize)
            .map(char::len_utf8)
            .sum::<usize>();
        self.before_crlf(index + count)
    }
    pub fn click(&mut self, x: f64, y: f64, extend: bool) {
        self.cursor = self.index_at(
            ((x - self.area.x + self.horizontal) * pango::SCALE as f64) as i32,
            ((y - self.area.y + self.scroll) * pango::SCALE as f64) as i32,
        );
        if !extend {
            self.anchor = self.cursor;
        }
        self.reveal = true;
    }
    fn layout_for_draw(
        &mut self,
        cr: &cairo::Context,
        width: f64,
        multiline: bool,
        numbered: bool,
    ) -> pango::Layout {
        let key = if multiline {
            ui::TextLayoutKey::for_draw(cr, width).map(|rendering| LayoutKey {
                revision: self.revision,
                rendering,
                monospace: self.monospace,
                language: self.language,
                numbered,
                syntax_palette: (self.monospace && self.language.is_some())
                    .then(syntax::palette_key),
            })
        } else {
            None
        };
        if let (Some(key), Some(layout)) = (&key, &self.layout)
            && self.layout_key.as_ref() == Some(key)
        {
            // Even a no-op PangoCairo update invalidates shaped lines.
            return layout.clone();
        }
        self.layout_key = key;
        let layout = ui::layout(
            cr,
            &self.text,
            if multiline { 15. } else { 13. },
            width,
            multiline,
        );
        if multiline && self.monospace {
            let mut font = layout.font_description().unwrap_or_default();
            font.set_family("monospace");
            layout.set_font_description(Some(&font));
            if let Some(language) = self.language {
                layout.set_attributes(Some(&syntax::attributes(&self.text, language)));
            }
        }
        if !multiline {
            layout.set_width(-1);
            layout.set_ellipsize(pango::EllipsizeMode::None);
        }
        self.gutter = numbered.then(|| gutter::Gutter::new(cr, &layout, &self.text));
        layout
    }
    pub fn draw(
        &mut self,
        cr: &cairo::Context,
        area: Rect,
        focused: bool,
        caret: bool,
        multiline: bool,
    ) {
        let mut area = area;
        let gutter = (multiline
            && self.monospace
            && self.language.is_some()
            && self.text.len() <= crate::preview::MAX_PREVIEW_BYTES
            && area.w >= 240.)
            .then(|| {
                // Even a file consisting only of LF cannot have more rows than this.
                let digits = (self.text.len() + 1).ilog10() + 1;
                18. + f64::from(digits.max(2)) * 8. * ui::chrome_scale()
            })
            .filter(|width| area.w - width >= 180.)
            .map(|width| {
                let gutter = Rect::new(area.x, area.y, width, area.h);
                area.x += width;
                area.w -= width;
                gutter
            });
        let layout = self.layout_for_draw(cr, area.w, multiline, gutter.is_some());
        let pos = layout.index_to_pos(self.cursor as i32);
        let cx = pos.x() as f64 / pango::SCALE as f64;
        let cy = pos.y() as f64 / pango::SCALE as f64;
        let ch = pos.height() as f64 / pango::SCALE as f64;
        if self.reveal {
            if cx < self.horizontal {
                self.horizontal = cx;
            }
            if !multiline && cx + 2. > self.horizontal + area.w {
                self.horizontal = cx + 2. - area.w;
            }
            if cy < self.scroll {
                self.scroll = cy;
            }
            if cy + ch > self.scroll + area.h {
                self.scroll = cy + ch - area.h;
            }
            self.reveal = false;
        }
        self.scroll = self
            .scroll
            .clamp(0., (layout.pixel_size().1 as f64 - area.h).max(0.));
        // A wheel scroll can hide the caret without moving it. Leave a
        // pixel for fractional clips and keep both blink phases identical.
        let caret_height = ch.max(17.);
        self.caret_offscreen =
            cy + caret_height < self.scroll - 1. || cy > self.scroll + area.h + 1.;
        if let (Some(gutter), Some(bounds)) = (&self.gutter, gutter) {
            gutter.draw(cr, bounds, self.scroll, self.cursor);
        }
        let _ = cr.save();
        cr.rectangle(area.x, area.y, area.w, area.h);
        cr.clip();
        cr.translate(area.x - self.horizontal, area.y - self.scroll);
        let range = self.selection();
        if (focused || self.highlight_selection) && !range.is_empty() {
            ui::color(cr, ui::select());
            draw_selection(cr, &layout, range);
        }
        ui::color(cr, ui::text_color());
        cr.move_to(0., 0.);
        pangocairo::functions::show_layout(cr, &layout);
        if focused && caret {
            ui::fill(cr, Rect::new(cx, cy, 1.5, caret_height), ui::accent());
        }
        if focused && !self.preedit.is_empty() {
            let preedit = ui::layout(cr, &self.preedit, 15., area.w - cx, false);
            if multiline && self.monospace {
                preedit.set_font_description(layout.font_description().as_ref());
            }
            ui::fill(
                cr,
                Rect::new(cx, cy, (preedit.pixel_size().0 as f64).max(8.), ch),
                ui::hover(),
            );
            cr.move_to(cx, cy);
            ui::color(cr, ui::accent());
            pangocairo::functions::show_layout(cr, &preedit);
            ui::fill(
                cr,
                Rect::new(cx, cy + ch - 1., preedit.pixel_size().0 as f64, 1.),
                ui::accent(),
            );
        }
        let _ = cr.restore();
        self.area = area;
        self.layout = Some(layout);
    }
    pub(crate) fn caret_may_be_visible(&self) -> bool {
        !self.caret_offscreen || self.reveal || self.layout.is_none() || !self.preedit.is_empty()
    }

    pub fn caret_position(&self) -> (f64, f64) {
        let pos = self
            .layout
            .as_ref()
            .map(|l| l.index_to_pos(self.cursor as i32));
        pos.map(|p| {
            (
                self.area.x + p.x() as f64 / pango::SCALE as f64 - self.horizontal,
                self.area.y + p.y() as f64 / pango::SCALE as f64 - self.scroll + 20.,
            )
        })
        .unwrap_or((self.area.x, self.area.y))
    }
}

fn draw_selection(cr: &cairo::Context, layout: &pango::Layout, range: Range<usize>) {
    // index_to_pos can walk the whole layout. Use line bounds to skip
    // offscreen rows before measuring the selected glyphs and bidi runs.
    let Ok((_, top, _, bottom)) = cr.clip_extents() else {
        return;
    };
    let units = f64::from(pango::SCALE);
    let mut iter = layout.iter();
    loop {
        let (y0, y1) = iter.line_yrange();
        if f64::from(y0) > bottom * units {
            break;
        }
        if f64::from(y1) >= top * units
            && let Some(line) = iter.line_readonly()
        {
            let offset = line.start_index();
            if offset as usize >= range.end {
                break;
            }
            let start = (offset as usize).max(range.start);
            let end = ((offset + line.length()) as usize).min(range.end);
            if start < end {
                // index_to_pos uses the logical height of the run containing
                // the first byte. The visual iterator may start elsewhere
                // in a bidirectional line. Keep the logical lookup then.
                let rect = if iter.index() == offset {
                    iter.run_extents().1
                } else {
                    layout.index_to_pos(offset)
                };
                for pair in line.x_ranges(start as i32, end as i32).as_chunks::<2>().0 {
                    cr.rectangle(
                        f64::from(pair[0]) / units,
                        f64::from(rect.y()) / units,
                        f64::from(pair[1] - pair[0]) / units,
                        f64::from(rect.height()) / units,
                    );
                }
            }
        }
        if !iter.next_line() {
            break;
        }
    }
    let _ = cr.fill();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn find_replace_all_and_current_each_create_one_undo_transaction() {
        let original = "cat\r\n中cat\ncat\r尾";
        let mut editor = Editor::new(original.into());
        let mut find = crate::find::Find::default();
        find.query.insert("cat");
        find.replacement.insert("🙂");
        assert_eq!(find.replace_all(&mut editor, 8 * 1024 * 1024).unwrap(), 3);
        assert_eq!(editor.undo.len(), 1);
        let replaced = editor.text.clone();
        editor.undo(false);
        assert_eq!(editor.text, original);
        editor.undo(true);
        assert_eq!(editor.text, replaced);
        find.query = Editor::new("🙂".into());
        find.replacement = Editor::new("x".into());
        find.sync(&mut editor);
        assert!(find.replace_current(&mut editor, 8 * 1024 * 1024).unwrap());
        assert_eq!(editor.undo.len(), 2);
        editor.undo(false);
        assert_eq!(editor.text, replaced);
    }

    #[test]
    fn word_erase_uses_navigation_boundaries_and_is_one_undo_step() {
        let mut editor = Editor::new("cafe\u{301}  déjà!".into());
        let split = "cafe\u{301}  ".len();
        editor.select(split..split);
        editor.erase(true, true);
        assert_eq!(editor.text, "déjà!");
        editor.undo(false);
        assert_eq!(editor.text, "cafe\u{301}  déjà!");

        let start = "cafe\u{301}".len();
        editor.select(start..start);
        editor.erase(false, true);
        assert_eq!(editor.text, "cafe\u{301}!");
        editor.undo(false);
        assert_eq!(editor.text, "cafe\u{301}  déjà!");

        editor.select(start..split);
        editor.erase(true, true);
        assert_eq!(editor.text, "cafe\u{301}déjà!");
        editor.select(start..start);
        editor.erase(true, false);
        assert_eq!(editor.text, "cafdéjà!");
    }

    #[test]
    fn home_and_end_respect_mixed_line_breaks_without_splitting_crlf() {
        let mut editor = Editor::new("甲\rβ\r\n尾\nend".into());
        let cr = "甲".len();
        let crlf = "甲\rβ".len();
        let lf = "甲\rβ\r\n尾".len();
        for (cursor, start, end) in [
            (0, 0, cr),
            (cr, 0, cr),
            (cr + 1, cr + 1, crlf),
            (crlf + 1, cr + 1, crlf),
            (crlf + 2, crlf + 2, lf),
            (lf + 1, lf + 1, editor.text.len()),
            (editor.text.len(), lf + 1, editor.text.len()),
        ] {
            editor.select(cursor..cursor);
            assert_eq!((editor.line_start(), editor.line_end()), (start, end));
        }
    }

    #[test]
    fn logical_caret_clamps_without_splitting_graphemes_or_crlf() {
        let text = "header\r\n👩‍💻e\u{301}\r\n尾";
        let mut editor = Editor::new(text.into());
        editor.move_to_position(2, 2);
        assert_eq!(editor.cursor, "header\r\n👩‍💻".len());
        assert_eq!(editor.position(), (2, 2));
        editor.move_to_position(2, 99);
        assert_eq!(&editor.text[editor.cursor..], "\r\n尾");
        assert_eq!(editor.position(), (2, 3));
        editor.move_to_position(99, 99);
        assert_eq!(editor.selection(), text.len()..text.len());
        assert_eq!(editor.position(), (3, 2));
    }

    #[test]
    fn code_indent_selected_lines_preserves_unicode_crlf_and_single_undo() {
        let source = "中e\u{301}\r\n    二\nthird";
        let mut e = Editor::new(source.into());
        e.monospace = true;
        let end = source.find("third").unwrap();
        // Reverse selection ends precisely at the next line's start.
        e.anchor = end;
        e.cursor = 0;
        assert!(e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::empty(), true));
        assert_eq!(e.text, "\t中e\u{301}\r\n\t    二\nthird");
        assert_eq!(e.selection(), 0..end + 2);
        assert!(e.cursor < e.anchor);
        assert_eq!(e.undo.len(), 1);
        e.undo(false);
        assert_eq!(e.text, source);
        e.undo(true);
        assert_eq!(e.text, "\t中e\u{301}\r\n\t    二\nthird");
        e.select(0..end + 2);
        e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT, true);
        assert_eq!(e.text, source);
        e.undo(false);
        assert_eq!(e.text, "\t中e\u{301}\r\n\t    二\nthird");
    }

    #[test]
    fn code_outdent_changes_only_the_line_after_a_bare_cr() {
        for after in ["\n", "\r"] {
            let source = format!("  first\r\t第二{after}third");
            let mut e = Editor::new(source.clone());
            e.monospace = true;
            let tab = Key::Named(NamedKey::Tab);
            e.move_to_position(2, 3);
            assert!(e.code_key(&tab, ModifiersState::SHIFT, true));
            assert_eq!(e.text, format!("  first\r第二{after}third"));
            assert_eq!(e.position(), (2, 2));
            assert_eq!(e.undo.len(), 1);
            e.undo(false);
            assert_eq!(e.text, source);
        }
    }

    #[test]
    fn reverse_code_indent_treats_crlf_as_one_break_and_skips_next_line_start() {
        let source = " 中\r    二\r\nthird\n next";
        let mut e = Editor::new(source.into());
        e.monospace = true;
        let tab = Key::Named(NamedKey::Tab);
        let end = source.find("third").unwrap();
        e.anchor = end;
        e.cursor = " ".len();
        assert!(e.code_key(&tab, ModifiersState::empty(), true));
        assert_eq!(e.text, "\t 中\r\t    二\r\nthird\n next");
        assert_eq!((e.cursor, e.anchor), (0, end + 2));
        assert_eq!(e.undo.len(), 1);
        assert!(e.code_key(&tab, ModifiersState::SHIFT, true));
        assert_eq!(e.text, source);
        assert_eq!((e.cursor, e.anchor), (0, end));
        e.undo(false);
        assert_eq!(e.text, "\t 中\r\t    二\r\nthird\n next");
        e.undo(false);
        assert_eq!(e.text, source);
    }

    #[test]
    fn code_outdent_clamps_caret_and_does_not_record_noops() {
        let mut e = Editor::new("  中\r\n\t二\nthird".into());
        e.monospace = true;
        e.cursor = 1;
        e.anchor = 1;
        e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT, true);
        assert_eq!(e.text, "中\r\n\t二\nthird");
        assert_eq!(e.cursor, 0);
        let revision = e.revision;
        e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT, true);
        assert_eq!(e.revision, revision);
        e.select_all();
        e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT, true);
        assert_eq!(e.text, "中\r\n二\nthird");
        e.undo(false);
        assert_eq!(e.text, "中\r\n\t二\nthird");
        let mut e = Editor::new("      x".into());
        e.monospace = true;
        e.cursor = 7;
        e.anchor = 7;
        e.code_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT, true);
        assert_eq!(e.text, "  x");
        assert_eq!(e.cursor, 3);
    }

    #[test]
    fn auto_indent_is_code_only_and_copies_only_prefix_before_insertion() {
        let mut e = Editor::new("\t  中\r\nnext".into());
        let enter = Key::Named(NamedKey::Enter);
        assert!(!e.code_key(&enter, ModifiersState::empty(), true));
        e.monospace = true;
        assert!(!e.code_key(&enter, ModifiersState::empty(), false));
        assert!(!e.code_key(&enter, ModifiersState::CONTROL, true));
        e.cursor = "\t  中".len();
        e.anchor = e.cursor;
        e.code_key(&enter, ModifiersState::empty(), true);
        assert_eq!(e.text, "\t  中\r\n\t  \r\nnext");
        assert_eq!(e.undo.len(), 1);
        e.undo(false);
        assert_eq!(e.text, "\t  中\r\nnext");
        e.cursor = 1;
        e.anchor = 1;
        e.code_key(&enter, ModifiersState::empty(), true);
        assert_eq!(e.text, "\t\r\n\t  中\r\nnext");
        let mut e = Editor::new("    first\nsecond".into());
        e.monospace = true;
        e.select(4..e.text.len());
        e.code_key(&enter, ModifiersState::empty(), true);
        assert_eq!(e.text, "    \n    ");
        e.undo(false);
        assert_eq!(e.text, "    first\nsecond");
    }

    #[test]
    fn enter_keeps_line_endings_in_plain_and_code_documents() {
        for (newline, label) in [("\n", "LF"), ("\r\n", "CRLF"), ("\r", "CR")] {
            let original = format!("first{newline}  中文{newline}  tail");
            let mut plain = Editor::new(original.clone());
            plain.move_to_position(2, 5);
            plain.insert_newline(false);
            assert_eq!(
                plain.text,
                format!("first{newline}  中文{newline}{newline}  tail")
            );
            assert_eq!(plain.position(), (3, 1));
            assert_eq!(plain.line_endings(), label);
            plain.undo(false);
            assert_eq!(plain.text, original);

            let mut code = Editor::new(original.clone());
            code.monospace = true;
            code.move_to_position(3, 7);
            assert!(code.code_key(&Key::Named(NamedKey::Enter), ModifiersState::empty(), true));
            assert_eq!(code.text, format!("{original}{newline}  "));
            assert_eq!(code.position(), (4, 3));
            assert_eq!(code.line_endings(), label);
            code.undo(false);
            assert_eq!(code.text, original);
        }
        let mut empty = Editor::new(String::new());
        empty.insert_newline(false);
        assert_eq!(empty.text, "\n");
    }

    #[test]
    fn enter_respects_local_mixed_line_endings_without_fusing_adjacent_breaks() {
        let mut edit = Editor::new("one\r\nmiddle\nend".into());
        edit.move_to_position(2, 4);
        edit.insert_newline(false);
        assert_eq!(edit.text, "one\r\nmid\ndle\nend");

        let mut edit = Editor::new("first\rmiddle\nlast".into());
        edit.move_to_position(2, 1);
        edit.insert_newline(false);
        assert_eq!(edit.text, "first\r\r\nmiddle\nlast");
        assert_eq!(edit.position(), (3, 1));
        edit.undo(false);
        assert_eq!(edit.text, "first\rmiddle\nlast");

        edit.select("fir".len().."first\rmiddle".len());
        edit.insert_newline(false);
        assert_eq!(edit.text, "fir\r\n\nlast");
    }

    #[test]
    fn separately_typed_characters_are_separate_undo_edits() {
        let source = "needle first\nneedle second\n";
        let mut editor = Editor::new(source.into());
        editor.select(13..19);
        for character in ["M", "A", "T", "C", "H"] {
            editor.insert(character);
        }
        assert_eq!(editor.text, "needle first\nMATCH second\n");
        editor.undo(false);
        assert_eq!(editor.text, "needle first\nMATC second\n");
        for _ in 0..4 {
            editor.undo(false);
        }
        assert_eq!(editor.text, source);
    }

    #[test]
    fn logical_position_and_newlines_are_unicode_safe_and_revision_cached() {
        let mut e = Editor::new("中e\u{301}👩‍💻\t\r\nnext\nlast".into());
        e.cursor = "中e\u{301}👩‍💻\t".len();
        assert_eq!(e.position(), (1, 5));
        assert_eq!(e.line_endings(), "混合换行");
        e.cursor += 1; // Defensive CRLF interior maps before the pair.
        assert_eq!(e.position(), (1, 5));
        e.cursor += 1;
        assert_eq!(e.position(), (2, 1));
        e.cursor = e.text.len();
        assert_eq!(e.position(), (3, 5));
        e.select_all();
        e.insert("a\r\nb");
        assert_eq!(e.position(), (2, 2));
        assert_eq!(e.line_endings(), "CRLF");
        e.select_all();
        e.insert("a\rb");
        assert_eq!(e.position(), (2, 2));
        assert_eq!(e.line_endings(), "CR");
        e.select_all();
        e.insert("");
        assert_eq!(e.position(), (1, 1));
        assert_eq!(e.line_endings(), "无换行");
    }

    #[test]
    fn cached_positions_match_full_scans_across_grapheme_and_newline_boundaries() {
        let mut text = "x".repeat(POSITION_STRIDE - 1);
        text.push_str("\r\n中e\u{301}\t👩🏽‍💻🇨🇳🇬🇧\r尾\n");
        text.push_str(&"z".repeat(POSITION_STRIDE));
        text.push_str(&"\u{301}".repeat(POSITION_STRIDE));
        text.push_str("!\r\n");
        let mut editor = Editor::new(text);
        let mut positions = vec![0, editor.text.len()];
        positions.extend(editor.text.char_indices().filter_map(|(i, c)| {
            ((i.abs_diff(POSITION_STRIDE) <= 56)
                || i.abs_diff(POSITION_STRIDE * 2) <= 56
                || i.abs_diff(editor.text.len()) <= 16
                || c == '\r')
                .then_some(i)
        }));
        for &cursor in positions.iter().rev().chain(&positions) {
            editor.select(cursor..cursor);
            let mut expected = (1, 1);
            for g in editor.text[..editor.before_crlf(cursor)].graphemes(true) {
                if matches!(g, "\r" | "\n" | "\r\n") {
                    expected = (expected.0 + 1, 1);
                } else {
                    expected.1 += 1;
                }
            }
            assert_eq!(editor.position(), expected, "offset {cursor}");
        }
        assert!(editor.metrics.checkpoints.len() <= editor.text.len() / POSITION_STRIDE);
    }

    #[test]
    fn editing_at_a_checkpoint_invalidates_the_joined_grapheme_and_preserves_the_prefix() {
        let mut editor = Editor::new("x".repeat(8 * POSITION_STRIDE + 1));
        let end = |editor: &mut Editor| {
            let offset = editor.text.len();
            editor.select(offset..offset);
            assert_eq!(
                editor.position(),
                (1, editor.text.graphemes(true).count() + 1)
            );
        };
        end(&mut editor);
        assert_eq!(editor.metrics.checkpoints.len(), 8);
        let at = 6 * POSITION_STRIDE;
        editor.select(at..at);
        editor.insert("\u{301}");
        assert_eq!(editor.metrics.checkpoints.len(), 5);
        assert_eq!(editor.position(), (1, at + 1));
        end(&mut editor);
        editor.undo(false);
        end(&mut editor);
        editor.undo(true);
        end(&mut editor);
        editor.select_all();
        editor.insert("");
        assert_eq!(editor.position(), (1, 1));
        assert!(editor.metrics.checkpoints.is_empty());
    }

    #[test]
    fn editing_between_cr_and_lf_updates_cached_newline_metrics() {
        let mut editor = Editor::new("\r\n".into());
        assert_eq!(editor.line_endings(), "CRLF");
        editor.select(2..2);
        editor.insert("尾");
        assert_eq!(
            editor.metrics.newlines.as_ref().map(Newlines::label),
            Some("CRLF")
        );
        editor.select(1..1);
        editor.insert("a");
        assert_eq!(
            editor.metrics.newlines.as_ref().map(Newlines::label),
            Some("混合换行")
        );
        assert_eq!(editor.line_endings(), "混合换行");
        assert_eq!(editor.position(), (2, 2));
        editor.undo(false);
        assert_eq!(editor.line_endings(), "CRLF");
        assert_eq!(editor.position(), (1, 1));
        editor.undo(true);
        assert_eq!(editor.line_endings(), "混合换行");
        editor.select(1..2);
        editor.insert("");
        assert_eq!(editor.line_endings(), "CRLF");
        assert_eq!(editor.position(), (1, 1));
    }

    #[test]
    fn newline_counts_match_full_scans_after_replacement_undo_and_redo() {
        fn check(editor: &mut Editor) {
            editor.line_endings();
            let counts = editor.metrics.newlines.as_ref().unwrap();
            let text = &editor.text;
            assert_eq!(
                (counts.cr, counts.lf, counts.pairs),
                (
                    text.matches('\r').count(),
                    text.matches('\n').count(),
                    text.matches("\r\n").count()
                ),
                "{text:?}"
            );
        }
        let pieces = ["", "\r", "\n", "\r\n", "\n\r", "中💡"];
        for left in pieces {
            for removed in pieces {
                for right in pieces {
                    for added in pieces {
                        let mut editor = Editor::new(format!("{left}{removed}{right}"));
                        check(&mut editor);
                        editor.select(left.len()..left.len() + removed.len());
                        editor.insert(added);
                        check(&mut editor);
                        editor.undo(false);
                        check(&mut editor);
                        editor.undo(true);
                        check(&mut editor);
                    }
                }
            }
        }
        let mut editor = Editor::new(format!("{}\r\n尾", "x".repeat(POSITION_STRIDE - 1)));
        check(&mut editor);
        editor.select(POSITION_STRIDE..POSITION_STRIDE);
        editor.insert("\n中\r");
        assert_eq!(editor.line_endings(), "CRLF");
        check(&mut editor);
        editor.select_all();
        editor.insert("🧭\n");
        assert!(editor.metrics.newlines.is_none());
        assert_eq!(editor.line_endings(), "LF");
        editor.undo(false);
        check(&mut editor);
    }

    #[test]
    fn clipped_selection_matches_full_layout_for_wrapped_and_mixed_runs() {
        let text = "Latin العربية abc שלום 中🙂 e\u{301} long wrapping words\r\n\n\t尾\r\
                    אבג abc العربية\n\u{200c}\u{fffd}𓂀ॐ\u{200f}🇺🇳ດॐ\u{2067}\n"
            .repeat(4);
        let units = f64::from(pango::SCALE);
        for scale in [1., 1.25, 2.] {
            let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 160).unwrap();
            surface.set_device_scale(scale, scale);
            let context = cairo::Context::new(&surface).unwrap();
            let layout = ui::layout(&context, &text, 15., 145., true);
            let height = f64::from(layout.pixel_size().1);
            assert!(layout.line_count() > 12);
            for scroll in [0., 18.5, height / 2., height - 55.5, height + 20.] {
                for range in [0..text.len(), 3..text.find('中').unwrap()] {
                    let mask = |clipped| {
                        let mut image =
                            cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 160).unwrap();
                        image.set_device_scale(scale, scale);
                        let cr = cairo::Context::new(&image).unwrap();
                        cr.rectangle(7.25, 3.75, 145., 55.5);
                        cr.clip();
                        cr.translate(7.25, 3.75 - scroll);
                        if clipped {
                            draw_selection(&cr, &layout, range.clone());
                        } else {
                            // Reference: let Cairo clip every rectangle in the document.
                            for line in layout.lines_readonly() {
                                let start = line.start_index().max(range.start as i32);
                                let end =
                                    (line.start_index() + line.length()).min(range.end as i32);
                                if start < end {
                                    let rect = layout.index_to_pos(line.start_index());
                                    for x in line.x_ranges(start, end).as_chunks::<2>().0 {
                                        cr.rectangle(
                                            f64::from(x[0]) / units,
                                            f64::from(rect.y()) / units,
                                            f64::from(x[1] - x[0]) / units,
                                            f64::from(rect.height()) / units,
                                        );
                                    }
                                }
                            }
                            cr.fill().unwrap();
                        }
                        drop(cr);
                        image.data().unwrap().to_vec()
                    };
                    let expected = mask(false);
                    if scroll == 0. {
                        assert!(expected.iter().any(|&byte| byte != 0));
                    }
                    assert!(mask(true) == expected, "{scale} {scroll} {range:?}");
                }
            }
        }
    }

    #[test]
    fn multiline_redraw_reuses_layout_and_matches_fresh_pixels() {
        fn pixels(editor: &mut Editor, width: f64, scale: f64, caret: bool) -> Vec<u8> {
            let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 300).unwrap();
            surface.set_device_scale(scale, scale);
            {
                let cr = cairo::Context::new(&surface).unwrap();
                editor.draw(&cr, Rect::new(0., 0., width, 140.), true, caret, true);
            }
            let data = surface.data().unwrap();
            data.to_vec()
        }

        let text = "Wrapped words 中e\u{301} and more words.\nArabic العربية";
        let mut editor = Editor::new(text.into());
        editor.select(1..9);
        pixels(&mut editor, 120., 1., true);
        let first = editor.layout.as_ref().unwrap().clone();
        let serial = first.serial();
        let blink = pixels(&mut editor, 120., 1., false);
        assert_eq!(editor.layout.as_ref(), Some(&first));
        assert_eq!(first.serial(), serial);

        let mut fresh = Editor::new(text.into());
        fresh.select(1..9);
        assert_eq!(blink, pixels(&mut fresh, 120., 1., false));
        assert_eq!(editor.caret_position(), fresh.caret_position());

        pixels(&mut editor, 100., 1., false);
        let resized = editor.layout.as_ref().unwrap().clone();
        assert_ne!(resized, first);

        let hidpi = pixels(&mut editor, 100., 2., false);
        let scaled = editor.layout.as_ref().unwrap().clone();
        assert_ne!(scaled, resized);
        assert_eq!(hidpi, pixels(&mut fresh, 100., 2., false));
        assert_eq!(editor.caret_position(), fresh.caret_position());

        editor.insert("changed");
        pixels(&mut editor, 100., 2., false);
        assert_ne!(editor.layout.as_ref(), Some(&scaled));
    }

    #[test]
    fn multiline_layout_rebuilds_when_transform_or_font_options_change() {
        let mut editor = Editor::new("Wrapped text 中文".into());
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 300).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let area = Rect::new(0., 0., 115., 140.);
        editor.draw(&cr, area, true, false, true);
        let initial = editor.layout.as_ref().unwrap().clone();

        cr.scale(1.25, 1.);
        editor.draw(&cr, area, true, false, true);
        let transformed = editor.layout.as_ref().unwrap().clone();
        assert_ne!(transformed, initial);

        let mut options = cr.font_options().unwrap();
        options.set_hint_metrics(cairo::HintMetrics::Off);
        cr.set_font_options(&options);
        editor.draw(&cr, area, true, false, true);
        assert_ne!(editor.layout.as_ref(), Some(&transformed));
    }

    #[test]
    fn syntax_accents_preserve_source_selection_history_and_preedit() {
        let mut editor = Editor::new("const 问候 = <h1>你好</h1>;\n".into());
        editor.insert("// edited\n");
        editor.select(3..8);
        editor.preedit = "正在输入".into();
        let source = editor.text.clone();
        let selection = editor.selection();
        let revision = editor.revision;
        let history = editor.undo.len();
        editor.set_language(Some("tsx"));
        editor.toggle_monospace();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 300).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let area = Rect::new(0., 0., 300., 200.);
        editor.draw(&cr, area, true, false, true);
        let first = editor.layout.as_ref().unwrap().clone();
        assert_eq!(first.text().as_str(), source);
        assert!(first.attributes().is_some());
        editor.draw(&cr, area, true, true, true);
        assert_eq!(editor.layout.as_ref(), Some(&first));
        assert_eq!(editor.text, source);
        assert_eq!(editor.selection(), selection);
        assert_eq!(editor.revision, revision);
        assert_eq!(editor.undo.len(), history);
        assert_eq!(editor.preedit, "正在输入");

        editor.set_language(Some("html"));
        editor.draw(&cr, area, true, false, true);
        assert_ne!(editor.layout.as_ref(), Some(&first));
        editor.toggle_monospace();
        editor.draw(&cr, area, true, false, true);
        assert!(editor.layout.as_ref().unwrap().attributes().is_none());
        assert_eq!(editor.text, source);
    }

    #[test]
    fn syntax_layout_cache_tracks_theme_colors() {
        let restore = crate::theme::NativeTheme::default();
        // Theme state is thread-local, matching the native window event thread.
        ui::apply_theme(restore.clone());
        let mut editor = Editor::new("let value = 42;".into());
        editor.monospace = true;
        editor.set_language(Some("rs"));
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 300).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let area = Rect::new(0., 0., 300., 200.);
        editor.draw(&cr, area, true, false, true);
        let first = editor.layout.as_ref().unwrap().clone();
        let first_key = syntax::palette_key();
        let mut light = restore.clone();
        light.colors[0] = (0.98, 0.98, 0.98);
        light.colors[4] = (0.05, 0.05, 0.05);
        light.colors[6] = (0.10, 0.30, 0.60);
        ui::apply_theme(light);
        editor.draw(&cr, area, true, false, true);
        let changed = editor.layout.as_ref().unwrap().clone();
        ui::apply_theme(restore);
        assert_ne!(
            first_key,
            editor.layout_key.as_ref().unwrap().syntax_palette.unwrap()
        );
        assert_ne!(changed, first);
        assert_eq!(changed.text(), first.text());
    }

    #[test]
    fn monospace_view_preserves_selection_and_logical_lines_across_wraps() {
        let mut e = Editor::new("WiWiWiWiWiWiWiWiWiWiWiWiWiWiWiWi\r\n中e\u{301}".into());
        e.select(0..2);
        let source = e.text.clone();
        let selection = e.selection();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 120, 400).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        e.toggle_monospace();
        e.draw(&cr, Rect::new(0., 0., 100., 400.), true, true, true);
        let layout = e.layout.as_ref().unwrap();
        assert_eq!(
            layout.font_description().unwrap().family().as_deref(),
            Some("monospace")
        );
        assert_eq!(
            layout.index_to_pos(0).width(),
            layout.index_to_pos(1).width()
        );
        assert!(layout.line_count() > 2, "soft wrapping remains active");
        assert_eq!(e.position(), (1, 3));
        for y in 0..200 {
            for x in [0, 10, 50, 99] {
                let index = e.index_at(x * pango::SCALE, y * pango::SCALE);
                assert!(source.is_char_boundary(index));
                assert_ne!(
                    index,
                    source.find("\r\n").unwrap() + 1,
                    "hit testing must not split CRLF"
                );
            }
        }
        e.toggle_monospace();
        e.draw(&cr, Rect::new(0., 0., 100., 400.), true, true, true);
        assert_eq!(e.text, source);
        assert_eq!(e.selection(), selection);
        assert_eq!(e.revision, 0);
        assert!(e.undo.is_empty());
    }

    #[test]
    fn mixed_newlines_are_single_editing_boundaries_and_render_as_lines() {
        let mut e = Editor::new("a\r\nb\nc".into());
        assert_eq!(e.line_end(), 1);
        e.cursor = e.line_end();
        e.anchor = e.cursor;
        e.insert("X");
        assert_eq!(e.text, "aX\r\nb\nc");
        // Enter at end of line inserts LF without splitting the existing CRLF.
        e.insert("\n");
        assert_eq!(e.text, "aX\n\r\nb\nc");
        e.undo(false);
        e.anchor = e.next();
        e.insert(""); // Delete consumes both CR and LF.
        assert_eq!(e.text, "aXb\nc");
        e.undo(false);
        e.cursor = 4; // beginning of b, after CRLF
        e.anchor = e.previous();
        e.insert(""); // Backspace also consumes the whole separator.
        assert_eq!(e.text, "aXb\nc");
        e.undo(false);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 300, 200).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        e.draw(&cr, Rect::new(0., 0., 300., 200.), true, true, true);
        let layout = e.layout.as_ref().unwrap();
        assert_eq!(layout.line_count(), 3);
        for y in 0..200 {
            for x in [0, 10, 30, 200, 299] {
                let index = e.index_at(x * pango::SCALE, y * pango::SCALE);
                assert_ne!(index, 3, "cursor must not split CRLF");
            }
        }
    }

    #[test]
    fn unicode_selection_and_undo_are_document_local() {
        let mut e = Editor::new("备忘 e\u{301}👩‍💻".into());
        e.cursor = e.text.len();
        e.anchor = e.previous();
        e.insert("");
        assert_eq!(e.text, "备忘 e\u{301}");
        e.anchor = e.previous();
        e.insert("文");
        assert_eq!(e.text, "备忘 文");
        e.undo(false);
        e.undo(false);
        assert_eq!(e.text, "备忘 e\u{301}👩‍💻");
        e.undo(true);
        assert_eq!(e.text, "备忘 e\u{301}");
        e.select_all();
        e.insert("新内容");
        e.undo(false);
        assert_eq!(e.text, "备忘 e\u{301}");
    }
}
