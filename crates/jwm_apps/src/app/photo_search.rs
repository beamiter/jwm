use super::{Action, App, Dialog, Hit};
use crate::{ui, viewer::PhotoSearch};
use winit::{
    event::KeyEvent,
    keyboard::{Key, ModifiersState, NamedKey},
};

impl App {
    pub(super) fn draw_photo_search(
        &mut self,
        cr: &cairo::Context,
        r: ui::Rect,
        view: &mut PhotoSearch,
    ) {
        let rect = |y, h| ui::Rect::new(r.x + 24., r.y + y, r.w - 48., h);
        ui::text(cr, "搜索图片", rect(16., 32.), 17., ui::text_color());
        let field = rect(53., 37.);
        ui::rounded(cr, field, ui::canvas());
        view.query.draw(
            cr,
            ui::Rect::new(field.x + 9., field.y + 6., field.w - 18., field.h - 12.),
            true,
            self.caret,
            false,
        );
        if view.query.text.is_empty() && view.query.preedit.is_empty() {
            ui::text(
                cr,
                "文件名、相机、镜头、拍摄日期、GPS 或 ICC",
                ui::Rect::new(field.x + 9., field.y + 6., field.w - 18., field.h - 12.),
                13.,
                ui::muted(),
            );
        }
        self.hits.push(Hit {
            rect: field,
            action: Action::PhotoSearchField,
            label: "图片搜索".into(),
        });
        ui::text(
            cr,
            "可用字段 name: camera: lens: date: gps: icc:",
            rect(94., 24.),
            12.,
            ui::muted(),
        );
        view.page_size = ((r.h - 181.) / 38.).floor().max(1.) as usize;
        view.step(0);
        for (position, hit) in view
            .rows
            .iter()
            .enumerate()
            .skip(view.offset)
            .take(view.page_size)
        {
            let row = rect(123. + (position - view.offset) as f64 * 38., 36.);
            if position == view.selected {
                ui::rounded(cr, row, ui::select());
            }
            let indent = 9.;
            let height = if hit.summary.is_empty() { 36. } else { 19. };
            photo_text(cr, &hit.title, row, indent, height, 13., ui::text_color());
            if !hit.summary.is_empty() {
                photo_text(
                    cr,
                    &hit.summary,
                    ui::Rect {
                        y: row.y + 18.,
                        ..row
                    },
                    indent,
                    18.,
                    11.,
                    ui::muted(),
                );
            }
            self.hits.push(Hit {
                rect: row,
                action: Action::PhotoSearchHit(hit.index, view.session, view.query.revision),
                label: hit.title.clone(),
            });
        }
        if view.rows.is_empty() && !view.loading() {
            ui::text(cr, "没有匹配的图片", rect(129., 32.), 14., ui::muted());
        }
        let status = ui::Rect {
            w: r.w - 148.,
            ..rect(r.h - 47., 28.)
        };
        photo_text(cr, &view.status(), status, 0., 28., 12., ui::muted());
        self.text_button(
            cr,
            ui::Rect::new(r.x + r.w - 112., r.y + r.h - 52., 88., 32.),
            "关闭",
            Action::Cancel,
            false,
        );
    }

    pub(super) fn photo_search_key(
        &mut self,
        event: &KeyEvent,
        mods: ModifiersState,
        clipboard: &mut Option<arboard::Clipboard>,
    ) -> bool {
        let Some(Dialog::PhotoSearch(view)) = &mut self.dialog else {
            return false;
        };
        match event.logical_key {
            Key::Named(NamedKey::Escape) => self.action(Action::Cancel),
            Key::Named(NamedKey::ArrowDown) => view.step(1),
            Key::Named(NamedKey::ArrowUp) => view.step(-1),
            Key::Named(NamedKey::PageDown) => view.step(view.page_size as isize),
            Key::Named(NamedKey::PageUp) => view.step(-(view.page_size as isize)),
            Key::Named(NamedKey::Enter) => {
                if !event.repeat
                    && view.query.preedit.is_empty()
                    && let Some(hit) = view.rows.get(view.selected)
                {
                    let action =
                        Action::PhotoSearchHit(hit.index, view.session, view.query.revision);
                    self.action(action);
                }
            }
            _ => {
                let revision = view.query.revision;
                if let Err(error) = view.query.key(event, mods, clipboard, false) {
                    self.error(error);
                    return true;
                }
                if revision != view.query.revision {
                    view.refresh();
                }
            }
        }
        true
    }
}

fn photo_text(
    cr: &cairo::Context,
    text: &str,
    row: ui::Rect,
    indent: f64,
    height: f64,
    size: f64,
    color: ui::Color,
) {
    let layout = ui::layout(cr, text, size, row.w - indent * 2., false);
    layout.set_ellipsize(pango::EllipsizeMode::End);
    ui::color(cr, color);
    cr.move_to(
        row.x + indent,
        row.y + (height - layout.pixel_size().1 as f64) / 2.,
    );
    pangocairo::functions::show_layout(cr, &layout);
}
