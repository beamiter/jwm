//! Fitted notification copy shares the board's control rectangles.
use super::{
    Bitmap, detail::excerpt, font, panel, panel::notices::NoticeBoard, surface::Surface, ui_theme,
};

pub(super) fn quiet_title(
    header: &panel::notices::QuietHeader,
    title: &str,
    description: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    let bar = header.bar;
    let (width, height) = bar.size;
    let mut sheet = Surface::new(width, height, description, scale)?;
    let ui = ui_theme::palette();
    // Keep the status beside its controls. On a narrow card the deadline
    // takes precedence over the inbox name and count.
    let status = sheet.label(&header.status, size, bar.label_width, ui.item_ink);
    let left = (bar.label_width - status.1 as f32 / scale).max(0.);
    if left >= 7. * size {
        let title = sheet.label(title, size * 1.15, left - 14., ui.panel_title_ink);
        sheet.put(title, 0., height * 0.5);
        sheet.put(status, left, height * 0.5);
    } else {
        sheet.put(status, 0., height * 0.5);
    }
    for (_, label, [x, _, w, h]) in bar.buttons() {
        let text = sheet.label(label, (size * 0.84).round().max(14.), w - 6., ui.item_ink);
        sheet.centered(text, x + w * 0.5, h * 0.5);
    }
    Some(sheet.image)
}

pub(super) fn rows(
    board: &NoticeBoard,
    description: &str,
    size: f32,
    scale: f32,
    icon_slot: f32,
) -> Bitmap {
    let width = board.metrics.list_width - icon_slot;
    let height = board.rows.len() as f32 * board.metrics.pitch + 4.;
    let Some(mut surface) = Surface::new(width, height, description, scale) else {
        return Default::default();
    };
    let ui = ui_theme::palette();
    let small = (size * 0.82).round().max(13.);
    let left = 12.;
    let right = width - 34.;
    for (i, row) in board.rows.iter().enumerate() {
        let center = 2. + (i as f32 + 0.5) * board.metrics.pitch;
        let sender = if row.count > 1 {
            format!("{}  ·  {}", row.app, row.count)
        } else {
            row.app.clone()
        };
        let sender = if row.suppressed {
            format!("{sender}  ·  quiet")
        } else {
            sender
        };
        let age = surface.label(&row.age, small, (right - left) * 0.3, ui.hint_ink);
        let age_width = age.1 as f32 / scale;
        let sender = surface.label(&sender, small, right - left - age_width - 12., ui.hint_ink);
        surface.put(sender, left, center - (size + 4.) * 0.5);
        surface.put(age, right - age_width, center - (size + 4.) * 0.5);
        let title = if row.urgency >= 2 {
            format!("!  {}", row.title)
        } else {
            row.title.clone()
        };
        let title = surface.label(&title, size, right - left, ui.item_ink);
        surface.put(title, left, center + (small + 4.) * 0.5);
        let arrow = surface.label("›", size, 20., ui.hint_ink);
        surface.centered(arrow, width - 15., center);
    }
    surface.image
}

pub(super) fn detail(board: &NoticeBoard, description: &str, size: f32, scale: f32) -> [Bitmap; 4] {
    let ui = ui_theme::palette();
    let small = (size * 0.84).round().max(14.);
    let mut output = std::array::from_fn(|_| Bitmap::default());
    if let Some(mut toolbar) = Surface::new(
        board.metrics.toolbar[0],
        board.metrics.toolbar[1],
        description,
        scale,
    ) {
        for (_, [x, y, w, h], label) in board.toolbar_buttons() {
            let text = toolbar.label(&label, small, w - 12., ui.item_ink);
            toolbar.centered(text, x + w * 0.5, y + h * 0.5);
        }
        output[0] = toolbar.image;
    }
    if board.metrics.detail_width <= 0. {
        return output;
    }
    let Some(mut surface) = Surface::new(
        board.metrics.detail_width,
        board.metrics.height,
        description,
        scale,
    ) else {
        return output;
    };
    let left = 18.;
    let width = board.metrics.detail_width - 2. * left;
    let limit = board.text_bottom();
    let heading = (size * 1.22).round();
    let line = font::ui_line_height(description, size).max(size * 1.3);
    let mut top = 18.;
    if board.confirming {
        let title = surface.label("Clear notifications?", heading, width, ui.panel_title_ink);
        surface.put(title, left, top + heading);
        top += heading * 2. + 10.;
        let lines = ((limit - top - 5.) / line).floor().max(1.) as usize;
        let text = excerpt(&board.message, description, size, width as u32, lines);
        let text = font::render_ui_rows(&text, description, size, scale, ui.item_ink, line);
        let height = text.2 as f32 / scale;
        if top + height <= limit {
            surface.put(text, left, top + height * 0.5);
        }
    } else if let Some(current) = &board.current {
        let row = &current.row;
        let sender = if row.urgency >= 2 {
            format!("{}  ·  Urgent", row.app)
        } else {
            row.app.clone()
        };
        let header = board
            .sender_slot()
            .map_or(width, |(_, rect)| rect[0] - left - 12.);
        let age = surface.label(&row.age, small, header * 0.3, ui.hint_ink);
        let age_width = age.1 as f32 / scale;
        let sender = surface.label(&sender, small, header - age_width - 12., ui.hint_ink);
        surface.put(sender, left, top + small * 0.6);
        surface.put(age, left + header - age_width, top + small * 0.6);
        top += small + 18.;
        let title = excerpt(&row.title, description, heading, width.max(0.) as u32, 2);
        let title =
            font::render_ui_rows(&title, description, heading, scale, ui.panel_title_ink, 0.);
        let title_height = title.2 as f32 / scale;
        if title_height > 0. && top + title_height <= limit {
            surface.put(title, left, top + title_height * 0.5);
            top += title_height + 12.;
        }
        if let Some(quiet) = &current.quiet {
            let quiet = surface.label(quiet, small, width, ui.hint_ink);
            let height = quiet.2 as f32 / scale;
            if top + height + 10. < limit {
                surface.put(quiet, left, top + height * 0.5);
                top += height + 10.;
            }
        }
        let body = current.body.as_str();
        let lines = ((limit - top - 4.) / line).floor().clamp(0., 32.) as usize;
        let body = excerpt(body, description, size, width.max(0.) as u32, lines);
        let body = font::render_ui_rows(&body, description, size, scale, ui.item_ink, line);
        let height = body.2 as f32 / scale;
        if top + height <= limit {
            surface.put(body, left, top + height * 0.5);
        }
    } else {
        let title = surface.label("Select a notification", heading, width, ui.panel_title_ink);
        surface.put(title, left, top + heading);
        top += heading * 2. + 10.;
        let message = if board.message.is_empty() {
            "Use Up and Down to browse messages. Search by sender, title or body."
        } else {
            &board.message
        };
        let lines = ((limit - top) / line).floor().clamp(0., 12.) as usize;
        let text = excerpt(message, description, size, width.max(0.) as u32, lines);
        let text = font::render_ui_rows(&text, description, size, scale, ui.hint_ink, line);
        let height = text.2 as f32 / scale;
        if top + height <= limit {
            surface.put(text, left, top + height * 0.5);
        }
    }
    for (_, [x, y, w, h], label) in board.detail_buttons() {
        let text = surface.label(&label, small, w - 12., ui.item_ink);
        surface.centered(text, x + w * 0.5, y + h * 0.5);
    }
    output[1] = surface.image;
    output
}
