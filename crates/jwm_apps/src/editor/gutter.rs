//! Derive line numbers from the editor's shaped layout. A wrapped line gets
//! one number, and scrolling does not rebuild or walk the off-screen rows.
use crate::ui::{self, Rect};

pub(super) struct Gutter {
    rows: Vec<(i32, i32)>, // source byte offset and Pango baseline
    label: pango::Layout,
}

impl Gutter {
    pub(super) fn new(cr: &cairo::Context, layout: &pango::Layout, source: &str) -> Self {
        let mut rows = Vec::new();
        let mut iter = layout.iter();
        loop {
            if let Some(line) = iter.line_readonly() {
                let start = line.start_index();
                if start == 0 || matches!(source.as_bytes()[start as usize - 1], b'\n' | b'\r') {
                    rows.push((start, iter.baseline()));
                }
            }
            if !iter.next_line() {
                break;
            }
        }
        let label = ui::layout(cr, "", 12., 1., false);
        label.set_width(-1);
        label.set_ellipsize(pango::EllipsizeMode::None);
        Self { rows, label }
    }

    pub(super) fn draw(&self, cr: &cairo::Context, area: Rect, scroll: f64, caret: usize) {
        let units = f64::from(pango::SCALE);
        let first = self
            .rows
            .partition_point(|&(_, y)| f64::from(y) < scroll * units);
        let current = self
            .rows
            .partition_point(|&(start, _)| start as usize <= caret);
        let _ = cr.save();
        cr.rectangle(area.x, area.y, area.w, area.h);
        cr.clip();
        ui::fill(
            cr,
            Rect::new(area.x + area.w - 10., area.y, 1., area.h),
            ui::line(),
        );
        let offset = f64::from(self.label.baseline()) / units;
        for (index, &(_, baseline)) in self.rows.iter().enumerate().skip(first.saturating_sub(1)) {
            let y = f64::from(baseline) / units - scroll;
            if y - offset >= area.h {
                break;
            }
            self.label.set_text(&(index + 1).to_string());
            let x = area.x + area.w - 18. - f64::from(self.label.pixel_size().0);
            ui::color(
                cr,
                if current == index + 1 {
                    ui::accent()
                } else {
                    ui::muted()
                },
            );
            cr.move_to(x, area.y + y - offset);
            pangocairo::functions::show_layout(cr, &self.label);
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Editor;

    #[test]
    fn logical_rows_follow_mixed_terminators_wraps_theme_scale_and_hits() {
        let source = format!("{}\r\n中\nB\rC\n", "long ".repeat(16));
        for scale in [1., 2.] {
            let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 800).unwrap();
            surface.set_device_scale(scale, scale);
            let cr = cairo::Context::new(&surface).unwrap();
            let mut editor = Editor::new(source.clone());
            editor.set_language(Some("tsx"));
            editor.monospace = true;
            editor.draw(&cr, Rect::new(10., 10., 330., 380.), true, false, true);
            let rows = &editor.gutter.as_ref().unwrap().rows;
            assert_eq!(rows.len(), 5);
            assert!(editor.layout.as_ref().unwrap().line_count() > 5);
            assert_eq!(rows[1].0 as usize, source.find('中').unwrap());
            let y = f64::from(rows[1].1) / f64::from(pango::SCALE);
            editor.click(editor.area.x + 1., editor.area.y + y - 2., false);
            assert_eq!(editor.position(), (2, 1));
            assert_eq!(editor.text, source);
            editor.draw(&cr, Rect::new(10., 10., 160., 210.), true, false, true);
            assert_eq!(editor.area.x, 10.);
            assert!(editor.gutter.is_none());
        }
    }
}
