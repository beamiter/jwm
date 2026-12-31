//! One raster plan for the X11 and Wayland system panels. Backends own
//! texture lifetime and upload; fitting, typography and field affordances
//! are shared. Positions and text budgets always use logical pixels.

mod activities;
mod calendar;
mod clock;
mod contrast;
mod detail;
mod filmstrip;
mod hub;
mod notices;
mod picker;
mod search;
mod shortcuts;
mod surface;
mod switcher;
mod timeline;
mod wallpapers;

pub(crate) use detail::{Detail, selected_image};
pub(crate) use picker::PickerLabels;
pub(crate) use search::{CaretClock, QueryLayout};

use super::{row_icons, system_ui_panel as panel, ui_theme};
use crate::backend::{api::SystemUiOverlay, compositor_font as font};
use panel::{PanelContents, Size};

pub(crate) const TRAILING: usize = 4;
pub(crate) const BUTTON_START: usize = TRAILING + 1;
pub(crate) const ROW_LABELS: usize = BUTTON_START + 3;
const DETAIL_START: usize = ROW_LABELS + 2;
pub(crate) const SLOTS: usize = DETAIL_START + detail::SLOTS;
type Bitmap = (Vec<u8>, u32, u32);

fn field_prompt(overlay: &SystemUiOverlay) -> Option<&'static str> {
    overlay
        .password_prompt
        .map(|p| p.placeholder)
        .or(overlay.query_prompt)
}

fn has_clear(overlay: &SystemUiOverlay) -> bool {
    !overlay.locked
        && field_prompt(overlay).is_some()
        && overlay.query.as_deref().is_some_and(|q| !q.is_empty())
}

/// The fifth texture holds either the empty-field prompt or the clear
/// button. Neither contributes to the caret position.
pub(crate) fn field_width(overlay: &SystemUiOverlay, query: f32, trailing: f32) -> f32 {
    let accessory = if trailing <= 0.0 {
        0.0
    } else if has_clear(overlay) {
        panel::QUERY_CLEAR_SLOT
    } else {
        6.0 + trailing
    };
    // Keep a stable field when the same input changes providers (for
    // example search -> calculator). The panel still caps this to the output.
    let minimum = if field_prompt(overlay).is_some() {
        400.0
    } else {
        0.0
    };
    (query + accessory).max(minimum)
}

fn trailing_position(
    layout: &PanelContents,
    query: Size,
    trailing: Size,
    clear: bool,
) -> Option<(f32, f32)> {
    let [x, y, w, h] = layout.query_field?;
    let (tw, th) = trailing;
    if tw <= 0.0 || th <= 0.0 || th > h {
        return None;
    }
    let left = if clear {
        let [bx, _, bw, _] = panel::query_clear_rect([x, y, w, h])?;
        if layout.query_text?[0] + query.0 + 2.0 > bx {
            return None;
        }
        bx + (bw - tw) * 0.5
    } else {
        layout.query_text?[0] + query.0 + 6.0
    };
    (left + tw <= x + w).then_some((left.round(), (y + (h - th) * 0.5).round()))
}

/// Visible decoration and input ownership are resolved together. When a
/// spring has not made enough room for the clear button, it cannot be hit.
#[derive(Default)]
pub(crate) struct SearchField {
    pub(crate) background: Option<panel::Control>,
    pub(crate) selection: Option<panel::Control>,
    pub(crate) caret: Option<panel::Control>,

    pub(crate) clear: bool,
    pub(crate) trailing_pos: Option<(f32, f32)>,
}

impl SearchField {
    pub(crate) fn clear_control(
        &self,
        layout: &PanelContents,
        style: &panel::ControlStyle<'_>,
        interaction: xbar_core::components::Interaction,
    ) -> Option<panel::Control> {
        if !self.clear {
            return None;
        }
        style.query_clear(layout.query_field?, interaction)
    }

    pub(crate) fn new(
        layout: &PanelContents,
        overlay: &SystemUiOverlay,
        style: &panel::ControlStyle<'_>,
        query: Size,
        trailing: Size,
        positions: &QueryLayout,
        clock: &mut CaretClock,
    ) -> Self {
        let Some(rect) = layout.query_field else {
            *clock = CaretClock::default();
            return Self::default();
        };
        let clear = has_clear(overlay);
        let trailing_pos = trailing_position(layout, query, trailing, clear);
        let editable = !overlay.locked
            && field_prompt(overlay).is_some()
            && overlay.preview_focus.is_none()
            && (!overlay.control_center || overlay.hub_search_active);
        let cursor = overlay
            .query_cursor
            .filter(|_| editable && !overlay.query_selected && overlay.password_prompt.is_none());
        let selected = overlay.query_selected || cursor.is_some_and(|c| c.anchor != c.caret);
        let selection = cursor.and_then(|cursor| {
            let origin = layout.query_text?;
            let a = positions.x(cursor.anchor)?.min(query.0);
            let b = positions.x(cursor.caret)?.min(query.0);
            let mut span = panel::query_caret_rect(rect, origin, a.min(b), query.1);
            let end = (origin[0] + a.max(b)).min(rect[0] + rect[2]);
            span[2] = end - span[0];
            (span[2] > 0. && a != b).then(|| panel::Control {
                rect: span,
                radius: 2.,
                fill: ui_theme::UiPalette::faded(
                    style.accent,
                    style.opacity * style.ui.selection_alpha,
                ),
                stroke: None,
            })
        });
        let caret_advance = positions
            .x(cursor.map_or(usize::MAX, |cursor| cursor.caret))
            .unwrap_or(query.0)
            .min(query.0);
        let lit = clock.paint(
            editable && !selected && layout.query_text.is_some(),
            std::time::Instant::now(),
        );
        let caret = layout
            .query_text
            .filter(|_| editable && lit)
            .map(|origin| panel::Control {
                rect: panel::query_caret_rect(rect, origin, caret_advance, query.1),
                radius: 1.0,
                fill: ui_theme::UiPalette::faded(style.accent, style.opacity),
                stroke: None,
            });
        Self {
            background: Some(style.field(rect, overlay.query_selected)),
            selection,
            caret,
            clear: clear && trailing_pos.is_some(),
            trailing_pos,
        }
    }
}

/// Small alpha mask with a knockout cross. It stays legible without an icon
/// font and does not require a separate shader or backdrop sample.
fn clear_icon(ink: [u8; 4], scale: f32) -> Bitmap {
    let side = (18.0 * scale.clamp(1.0, 4.0)).round() as u32;
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let distance = |v: u32| ((v as f32 + 0.5) - side as f32 * 0.5).abs() / scale;
            let (u, v) = (distance(x), distance(y));
            let circle = 8.5 - u.hypot(v);
            let cross = (u - v).abs().max(u + v - 6.0) * std::f32::consts::FRAC_1_SQRT_2 - 0.85;
            let alpha = (circle.min(cross) * scale + 0.5).clamp(0.0, 1.0);
            pixels.extend_from_slice(&[
                ink[0],
                ink[1],
                ink[2],
                (alpha * 0.78 * ink[3] as f32).round() as u8,
            ]);
        }
    }
    (pixels, side, side)
}

fn row_pitch(overlay: &SystemUiOverlay, height: f32, size: f32, ui: &ui_theme::UiPalette) -> f32 {
    if overlay.locked || overlay.tags_grid.is_some() || overlay.filmstrip.is_some() {
        return 0.0;
    }
    // The scrolling guard line consumes texture memory, not screen space.
    let guard = overlay
        .list_viewport
        .map_or(0, |view| view.rows.saturating_sub(view.visible_rows));
    let rows = overlay.items.len().saturating_sub(guard);
    let available = panel::ListBands {
        title: !overlay.title.is_empty(),
        query: overlay.query.is_some(),
        preview_actions: overlay.preview_actions || overlay.password_prompt.is_some(),
        hint: !overlay.hint.is_empty(),
    }
    .available_height(height, size, ui);
    let available = available
        - overlay
            .wallpaper_timeline
            .map_or(0., |strip| strip.extra_height(size));
    ui.semantic_tokens()
        .list_row_height(size, available.max(0.), rows)
        .max(1.0)
}

/// A new split changes the row width and hit map. Moving within it
/// changes the independent detail textures only.
pub(crate) fn invalidations(
    old: Option<&SystemUiOverlay>,
    new: Option<&SystemUiOverlay>,
    viewport_changed: bool,
) -> (bool, bool) {
    match (old, new) {
        (Some(old), Some(new)) => {
            // The overview fits its header and footer to the grid width.
            // Individual workspace labels have their own texture cache.
            let grid_shape = |ui: &SystemUiOverlay| {
                ui.tags_grid
                    .as_ref()
                    .map(|grid| (grid.cells.len(), grid.cols))
            };
            let film_shape = |ui: &SystemUiOverlay| {
                ui.filmstrip.as_ref().map(|strip| {
                    (
                        strip.cells.len(),
                        strip.selected,
                        strip.comparison,
                        strip.button_press,
                        strip.examples,
                        strip.paused,
                    )
                })
            };
            // The submitted pin slots can change with the highlight.
            // Rasterize again only if a button label also changed.
            let pin_labels = |ui: &SystemUiOverlay| {
                ui.pin_controls
                    .map(|controls| (controls.moves.map(|m| m.is_some()), controls.shortcuts))
            };
            let full = viewport_changed
                || pin_labels(old) != pin_labels(new)
                || old.title != new.title
                || old.query != new.query
                || old.query_prompt != new.query_prompt
                || old.password_prompt != new.password_prompt
                || old.picker != new.picker
                || old.search_tabs != new.search_tabs
                || old.quiet_bar != new.quiet_bar
                || old.snap_assist != new.snap_assist
                || old.switcher_can_restore_pair != new.switcher_can_restore_pair
                || old.switcher != new.switcher
                || (old.switcher.is_some() && old.scroll != new.scroll)
                || old.picker_metrics() != new.picker_metrics()
                || old.picker_detail.is_some() != new.picker_detail.is_some()
                || old.reserved_digits != new.reserved_digits
                || old.wallpaper_timeline != new.wallpaper_timeline
                || old.wallpaper_rows != new.wallpaper_rows
                || old.activity_rows != new.activity_rows
                || old.row_details != new.row_details
                || old.preview_actions != new.preview_actions
                || old.hub_grid != new.hub_grid
                || old.calculator_visual != new.calculator_visual
                || old.calendar != new.calendar
                || old.shortcuts != new.shortcuts
                || grid_shape(old) != grid_shape(new)
                || film_shape(old) != film_shape(new)
                || old.notices().map(|b| (&b.metrics, &b.rows))
                    != new.notices().map(|b| (&b.metrics, &b.rows))
                || old.items != new.items
                || old.hint != new.hint;
            let notices = match (old.notices(), new.notices()) {
                (Some(a), Some(b)) => !a.same_detail(b),
                (None, None) => false,
                _ => true,
            };
            (
                full,
                old.picker_detail != new.picker_detail
                    || old.launcher_preview().is_some() != new.launcher_preview().is_some()
                    || notices,
            )
        }
        (None, None) => (false, false),
        _ => (true, true),
    }
}

fn icon_replaces_label(overlay: &SystemUiOverlay, row: usize) -> bool {
    if overlay.switcher.is_some() {
        return true;
    }
    if let Some(grid) = overlay.hub() {
        return grid.media().is_some_and(|(slot, _)| slot == row);
    }
    overlay
        .items
        .get(row)
        .is_some_and(|text| row_icons::strip_icon_placeholder(text).is_some())
}

/// A row can keep the same label when its icon changes. Losing an available
/// image or switching to an already loaded one has no future upload to wake
/// the label cache. Adding or removing the entire column is handled by layout.
pub(crate) fn icon_band_changes_text(
    overlay: Option<&SystemUiOverlay>,
    old: Option<&[Option<String>]>,
    new: Option<&[Option<String>]>,
    loaded: impl Fn(&str) -> bool,
) -> bool {
    let (Some(overlay), Some(old), Some(new)) = (overlay, old, new) else {
        return false;
    };
    if std::ptr::eq(old, new) {
        return false;
    }
    old.iter()
        .zip(new)
        .enumerate()
        .any(|(row, (before, after))| {
            before != after
                && icon_replaces_label(overlay, row)
                && before.as_deref().is_some_and(&loaded) != after.as_deref().is_some_and(&loaded)
        })
}

/// Which parts of the currently displayed panel change on upload or eviction.
/// App names have a reserved icon column even before their image arrives.
/// Window and clipboard rows lose a fallback glyph, cards and the media tile
/// lose a painted placeholder. Those changes need new text pixels as well.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct IconChange {
    pub redraw: bool,
    pub text: bool,
}

pub(crate) fn icon_change(
    overlay: Option<&SystemUiOverlay>,
    icons: Option<&[Option<String>]>,
    uploaded: &str,
    evicted: Option<&str>,
) -> IconChange {
    let mut change = IconChange::default();
    let Some((overlay, icons)) = overlay.zip(icons) else {
        return change;
    };
    for (row, icon) in icons.iter().enumerate() {
        let Some(path) = icon.as_deref() else {
            continue;
        };
        if path != uploaded && Some(path) != evicted {
            continue;
        }
        change.redraw = true;
        if icon_replaces_label(overlay, row) {
            change.text = true;
            break;
        }
    }
    change
}

/// Changing the highlight must not invalidate the list, hit map, or
/// search-field textures. Empty slots retire superseded details.
pub(crate) fn updates<F: Fn(&str) -> bool>(
    overlay: &SystemUiOverlay,
    viewport: panel::Rect,
    scale: f32,
    icons: Option<&[Option<String>]>,
    uploaded: F,
    dirty: (bool, bool),
    positions: &mut QueryLayout,
) -> impl Iterator<Item = (usize, Bitmap)> + use<F> {
    let (full, detail) = dirty;
    if full {
        *positions = QueryLayout::default();
    }
    let scroll = (!full).then(|| positions.scroll(overlay)).flatten();
    // Card labels share one transparent plane. Selection and hover stay
    // separate so cycling never invalidates a page's glyphs.
    let cards = overlay.switcher_geometry(viewport);
    let labels = cards.as_ref().filter(|_| full).map(|geometry| {
        let mut slots: [Bitmap; SLOTS] = Default::default();
        slots[2] = switcher::raster(overlay, geometry, scale, icons, &uploaded);
        slots
    });
    let list = cards.is_none();
    scroll
        .into_iter()
        .map(|bitmap| (1, bitmap))
        .chain(labels.into_iter().flatten().enumerate())
        .chain(
            (list && full)
                .then(|| rasterize(overlay, viewport, scale, icons, uploaded, positions))
                .into_iter()
                .flatten()
                .enumerate()
                .chain(
                    (DETAIL_START..SLOTS).zip(
                        (list && (full || detail))
                            .then(|| detail::rasterize(overlay, viewport, scale))
                            .into_iter()
                            .flatten(),
                    ),
                ),
        )
}

/// Upload one bitmap at a time. Large lists keep the rasterizer's allocation
/// limit, and selection/scroll-only frames never reach this path.
pub(crate) fn rasterize<F: Fn(&str) -> bool>(
    overlay: &SystemUiOverlay,
    viewport: panel::Rect,
    scale: f32,
    icons: Option<&[Option<String>]>,
    uploaded: F,
    positions: &mut QueryLayout,
) -> impl Iterator<Item = Bitmap> + use<F> {
    let config = crate::config::CONFIG.load();
    let description = config.system_ui_font().to_owned();
    let size = font::ui_font_pixel_size(&description);
    let ui = ui_theme::palette();
    let card = !overlay.locked && overlay.tags_grid.is_none() && overlay.filmstrip.is_none();
    let (title_size, query_size, hint_size) = if card {
        (
            (size * 1.22).round(),
            (size * 1.1).round(),
            (size * 0.9).round().max(14.0),
        )
    } else if overlay.tags_grid.is_some() || overlay.filmstrip.is_some() {
        (
            (size * 1.28).round().min(26.),
            size,
            (size * 0.94).round().min(20.),
        )
    } else {
        (size, size, size)
    };
    let available_width = panel::max_content_width(viewport[2]);
    let mut content_width = available_width;
    let mut film_title = None;
    let film_caption = overlay.filmstrip.as_ref().and_then(|strip| {
        let geometry =
            super::layout_strip::picker_geometry(viewport, strip.cells.len(), strip.selected);
        content_width = geometry.strip[2].floor() as u32;
        film_title =
            filmstrip::heading(strip, &geometry, &overlay.title, &description, size, scale);
        filmstrip::caption(
            strip,
            &geometry,
            overlay.items.first()?,
            &description,
            size,
            scale,
        )
    });
    if let Some(grid) = &overlay.tags_grid {
        let geo = super::tags_grid::grid_geometry(viewport, grid.cells.len(), grid.cols);
        let inset = geo.title[0] - geo.panel[0];
        content_width = (geo.panel[2] - 2. * inset).floor() as u32;
    }
    if let Some((width, _)) = activities::metrics(overlay, viewport, size) {
        content_width = width as u32;
    }
    let guide = (!overlay.shortcuts.is_empty()
        && overlay.shortcuts.len() == overlay.items.len()
        && !overlay.locked)
        .then(|| panel::ShortcutLayout::new([viewport[2], viewport[3]], size));
    if let Some(layout) = &guide {
        content_width = layout.width as u32;
    }
    if let Some(board) = overlay.notices() {
        content_width = board.metrics.content_width() as u32;
    }
    if !overlay.wallpaper_rows.is_empty() || wallpapers::has_tabs(overlay) {
        // Keep the frame still as the highlighted image and its badges change.
        let tabs = overlay.search_tabs.map_or(0., |t| t.size.0);
        content_width = panel::timeline::content_width(content_width, size, tabs);
    }
    let mut query_width = panel::query_text_width(content_width.min(available_width));
    // Reserve an actionable clear target only when the text still has
    // room. The masked password field keeps its dedicated lock affordance.
    let clear = has_clear(overlay)
        && content_width >= 2 * panel::QUERY_CLEAR_SLOT as u32
        && (overlay.password_prompt.is_some()
            || query_width >= panel::QUERY_CLEAR_SLOT as u32 + search::text_reserve(query_size));
    if clear {
        query_width = query_width.saturating_sub(panel::QUERY_CLEAR_SLOT as u32);
    }
    let panes = panel::PickerPanes::new(overlay, viewport);
    let items_width = panes
        .list_width(content_width)
        .saturating_sub(if icons.is_some() {
            panel::ROW_ICON_SLOT as u32
        } else {
            0
        });
    let fit = |s: &str, px: f32, width: u32| font::fit_ui_text_lines(s, &description, px, width);
    let title_width = overlay
        .notices()
        .map_or(content_width, |board| board.metrics.title_width());
    let footer = panel::FooterKind::for_overlay(overlay);
    let mut scope_labels = overlay
        .search_tabs
        .and_then(|tabs| picker::scope_labels(tabs, &description, scale, ui))
        .or_else(|| {
            overlay.quiet_bar.as_deref().and_then(|bar| {
                notices::quiet_title(bar, &overlay.title, &description, size, scale)
            })
        })
        .or(film_title);
    if footer == panel::FooterKind::Meeting {
        scope_labels = clock::heading(overlay, title_width, &description, size, scale, ui);
    }
    if overlay.tags_grid.is_some()
        && let Some(query) = overlay.query.as_deref()
    {
        scope_labels = search::workspace_header(
            query,
            &overlay.title,
            &description,
            title_size,
            scale,
            title_width,
        );
    }
    let title = if scope_labels.is_some() {
        String::new()
    } else {
        fit(&overlay.title, title_size, title_width)
    };
    let query = overlay
        .query
        .as_deref()
        .filter(|_| overlay.tags_grid.is_none());
    let trailing = if query == Some("")
        && !overlay.locked
        && let Some(prompt) = field_prompt(overlay)
    {
        let used = search::icon_slot(query_size, query_width);
        fit(prompt, size, query_width.saturating_sub(used + 6))
    } else {
        String::new()
    };
    let pitch = row_pitch(overlay, viewport[3], size, ui);
    let pitch = if overlay.picker_metrics().is_some() {
        pitch.max(font::ui_line_height(&description, size))
    } else {
        pitch
    };
    let label_size = (size * 0.82).round().max(13.);
    let (labels, count) = picker::labels(overlay, pitch, items_width);
    let raster_label = |text: &str, px, spacing| {
        if text.is_empty() {
            Bitmap::default()
        } else {
            font::render_ui_rows(text, &description, px, scale, ui.hint_ink, spacing)
        }
    };
    let label_bitmap = if !labels.is_empty() && !overlay.row_details.is_empty() {
        let bitmap = font::render_aligned_rows(
            &labels,
            &description,
            label_size,
            scale,
            ui.hint_ink,
            pitch,
            true,
        );
        // A short viewport should still show the copy's content first.
        if bitmap.1 as f32 / scale > items_width as f32 * 0.43 {
            Bitmap::default()
        } else {
            bitmap
        }
    } else {
        raster_label(&labels, label_size, pitch)
    };
    let count_bitmap = raster_label(&count, hint_size, 0.0);
    let label_width = picker::reserved_width(label_bitmap.1 as f32 / scale);
    let items_width = items_width.saturating_sub(label_width.ceil() as u32);
    let mut grid_bitmap = overlay.hub().map(|grid| {
        let cover_loaded = grid
            .media()
            .and_then(|(i, _)| icons?.get(i)?.as_deref())
            .is_some_and(&uploaded);
        hub::raster(grid, &description, size, scale, cover_loaded)
    });
    if overlay.picker == Some(crate::backend::api::SystemUiPicker::Calculator)
        && panes.detail_width().is_some()
        && let Some(detail) = overlay.picker_detail.as_ref()
    {
        use crate::backend::api::CalculatorVisual;
        grid_bitmap = overlay
            .calculator_visual
            .as_ref()
            .and_then(|visual| match visual {
                // Meeting plans use a single full-width comparison below.
                CalculatorVisual::Meeting(_) => None,
                CalculatorVisual::Clock(answer) => {
                    clock::raster(answer, panes, &description, size, scale, ui)
                }
                CalculatorVisual::Contrast(answer) => {
                    contrast::raster(*answer, &detail.title, panes, &description, size, scale, ui)
                }
            })
            .or_else(|| detail::answer(&detail.title, panes, &description, size, scale, ui));
    } else if let Some(crate::backend::api::CalculatorVisual::Meeting(rows)) =
        &overlay.calculator_visual
        && !overlay.locked
        && overlay.items.len() == 1
    {
        grid_bitmap = clock::meeting(
            rows,
            [items_width as f32, viewport[3]],
            &description,
            size,
            scale,
            ui,
        );
    } else if let Some(crate::backend::api::CalculatorVisual::Contrast(answer)) =
        &overlay.calculator_visual
        && !overlay.locked
        && let [summary] = overlay.items.as_slice()
    {
        grid_bitmap = contrast::compact(
            *answer,
            summary,
            &description,
            size,
            scale,
            items_width,
            pitch,
        );
    }
    if grid_bitmap.is_none()
        && !overlay.locked
        && overlay.picker == Some(crate::backend::api::SystemUiPicker::Calculator)
        && let Some(detail) = &overlay.picker_detail
    {
        grid_bitmap =
            detail::compact_binary(&detail.title, &description, size, scale, items_width, pitch);
    }
    if let Some(bitmap) = activities::raster(overlay, viewport, &description, size, scale) {
        grid_bitmap = Some(bitmap);
    }
    if let Some(board) = overlay.notices() {
        let icon_slot = if icons.is_some() {
            panel::ROW_ICON_SLOT
        } else {
            0.
        };
        grid_bitmap = Some(notices::rows(board, &description, size, scale, icon_slot));
    }
    if let Some(bitmap) = wallpapers::raster(overlay, items_width, pitch, &description, size, scale)
    {
        grid_bitmap = Some(bitmap);
    }
    if let Some(layout) = &guide {
        grid_bitmap = shortcuts::raster(&overlay.shortcuts, layout, &description, size, scale);
    }
    if let Some(month) = overlay.calendar {
        content_width = month.width as u32;
        grid_bitmap = Some(calendar::raster(
            month,
            overlay.items.first().map_or("", String::as_str),
            &description,
            scale,
        ));
    }
    if film_caption.is_some() {
        grid_bitmap = film_caption;
    }
    let items = if grid_bitmap.is_some() {
        String::new()
    } else {
        fit(
            &row_icons::items_text(&overlay.items, icons, uploaded),
            size,
            items_width,
        )
    };
    // The footer uses a full-text fallback on extremely narrow displays.
    // Never abbreviate a destructive decision to an ambiguous ellipsis.
    let count = footer.count().max(1) as u32;
    let available =
        content_width.saturating_sub((count - 1) * panel::FooterKind::GAP as u32) / count;
    let budget = available.saturating_sub(18);
    let submit;
    let labels = if let Some(prompt) = overlay.password_prompt {
        submit = format!("{}  Enter", prompt.submit);
        [
            ("Cancel  Esc", "Cancel"),
            (submit.as_str(), prompt.submit),
            ("", ""),
        ]
    } else if let panel::FooterKind::Pins(controls) = footer {
        // Shorten both labels together so only a custom binding can
        // suppress one of the two shortcut hints on a compact panel.
        let plain = ["Move up", "Move down"];
        let labels = [
            ["Move up   Ctrl+↑", "Move down   Ctrl+↓"],
            ["Up   Ctrl+↑", "Down   Ctrl+↓"],
        ]
        .into_iter()
        .find(|pair| {
            pair.iter()
                .all(|text| font::measure_ui_text_width(text, &description, hint_size) <= budget)
        })
        .unwrap_or(plain);
        let choice = |i: usize| {
            let label = if controls.moves[i].is_none() {
                ["At top", "At bottom"][i]
            } else if controls.shortcuts[i] {
                labels[i]
            } else {
                plain[i]
            };
            (label, label)
        };
        [choice(0), choice(1), ("", "")]
    } else if footer == panel::FooterKind::Meeting {
        use crate::backend::api::MeetingAction;
        MeetingAction::ALL.map(|action| match action {
            MeetingAction::Earlier => ("15 min earlier", "-15 m"),
            MeetingAction::Reset => ("Reset time", "Reset"),
            MeetingAction::Later => ("15 min later", "+15 m"),
        })
    } else {
        [
            ("Revert  Esc", "Revert"),
            ("Keep session", "Keep"),
            ("Save all  Ctrl+S", "Save"),
        ]
    };
    let buttons = labels.map(|(long, short)| {
        let label = if footer == panel::FooterKind::None || !card || long.is_empty() {
            ""
        } else if font::measure_ui_text_width(long, &description, hint_size) <= budget {
            long
        } else if font::measure_ui_text_width(short, &description, hint_size) <= budget {
            short
        } else {
            ""
        };
        (label.to_owned(), hint_size, ui.item_ink, 0.)
    });
    let hint = if let Some(text) = picker::commands(overlay, |text| {
        font::measure_ui_text_width(text, &description, hint_size) <= content_width
    }) {
        text
    } else if (overlay.picker == Some(crate::backend::api::SystemUiPicker::Clipboard)
        && overlay.query_prompt.is_some())
        || overlay.notices().is_some()
        || overlay.quiet_bar.is_some()
        || overlay.tags_grid.is_some()
        || overlay.filmstrip.is_some()
        || overlay.search_tabs.is_some()
        || overlay.calendar.is_some()
        || guide.is_some()
    {
        // Show only complete commands. A clipped bulk-delete label can lose
        // the distinction between keeping pins and clearing all history.
        // Leave room for Escape alongside Compare, Pause and Enter on
        // compact strips. Keep any shortcuts hidden by user bindings hidden.
        let compact;
        let mut text = if overlay.filmstrip.is_some() && content_width < 420 {
            compact = overlay
                .hint
                .replace("  compare", "  swap")
                .replace("Enter  apply", "Enter  OK")
                .replace("Esc  cancel", "Esc  undo");
            compact.as_str()
        } else {
            overlay.hint.as_str()
        };
        while font::measure_ui_text_width(text, &description, hint_size) > content_width {
            let gap = if overlay.notices().is_some()
                || overlay.quiet_bar.is_some()
                || overlay.tags_grid.is_some()
                || overlay.filmstrip.is_some()
            {
                "    "
            } else {
                "   "
            };
            let Some((shorter, _)) = text.rsplit_once(gap) else {
                text = "";
                break;
            };
            text = shorter;
        }
        text.to_owned()
    } else {
        fit(&overlay.hint, hint_size, content_width)
    };
    let mut timeline_bitmap = overlay
        .wallpaper_timeline
        .and_then(|strip| timeline::raster(strip, &description, scale));
    let mut query_bitmap = query.map(|_| {
        positions.rasterize(
            overlay,
            &description,
            query_size,
            scale,
            query_width,
            ui.query_ink,
        )
    });
    [
        (title, title_size, ui.panel_title_ink, 0.0),
        (String::new(), query_size, ui.query_ink, 0.0),
        (items, size, ui.item_ink, pitch),
        (hint, hint_size, ui.hint_ink, 0.0),
        (trailing, size, ui.hint_ink, 0.0),
    ]
    .into_iter()
    .chain(buttons)
    .enumerate()
    .map(move |(slot, (text, px, ink, pitch))| {
        if slot == 0
            && let Some(bitmap) = scope_labels.take()
        {
            bitmap
        } else if slot == 2
            && let Some(bitmap) = grid_bitmap.take()
        {
            bitmap
        } else if slot == 3
            && let Some(bitmap) = timeline_bitmap.take()
        {
            bitmap
        } else if slot == 1 {
            query_bitmap.take().unwrap_or_default()
        } else if slot == TRAILING && clear {
            clear_icon(ink, scale)
        } else if text.is_empty() {
            (Vec::new(), 0, 0)
        } else {
            font::render_ui_rows(&text, &description, px, scale, ink, pitch)
        }
    })
    .chain([label_bitmap, count_bitmap])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::SystemUiListViewport;

    #[test]
    fn unchanged_window_labels_track_missing_failed_and_cached_icons() {
        let overlay = SystemUiOverlay {
            items: vec![
                format!("{}Report", row_icons::WINDOW_ROW_GLYPH),
                "Browser".into(),
            ],
            ..Default::default()
        };
        let loaded = |path: &str| matches!(path, "ready" | "cached");
        let names = [
            Some("ready".to_string()),
            Some("cached".into()),
            Some("failed".into()),
            None,
        ];
        for slot in 0..2 {
            for old in &names {
                for new in &names {
                    let mut before = [Some("ready".into()), Some("ready".into())];
                    before[slot] = old.clone();
                    let mut after = before.clone();
                    after[slot] = new.clone();
                    let changed =
                        icon_band_changes_text(Some(&overlay), Some(&before), Some(&after), loaded);
                    let text = |band: &[Option<String>]| {
                        row_icons::items_text(&overlay.items, Some(band), loaded)
                    };
                    assert_eq!(changed, text(&before) != text(&after));
                }
            }
        }
    }

    #[test]
    fn icon_changes_only_rebuild_labels_whose_fallback_pixels_change() {
        use row_icons::{CLIPBOARD_PNG_GLYPH, WINDOW_ROW_GLYPH};
        let mut overlay = SystemUiOverlay {
            items: vec![
                "Browser".into(),
                format!("{WINDOW_ROW_GLYPH}Report"),
                format!("{CLIPBOARD_PNG_GLYPH}Image"),
                "Editor".into(),
            ],
            ..Default::default()
        };
        let mut icons = [
            Some("browser".to_string()),
            Some("report".into()),
            Some("image".into()),
            None,
        ];
        // A repeated path can replace a later glyph as well as a plain app icon.
        for report in ["report", "browser"] {
            icons[1] = Some(report.into());
            for new in ["browser", "report", "image", "background"] {
                for cold in [None, Some("browser"), Some("image"), Some("old")] {
                    if cold == Some(new) {
                        continue;
                    }
                    let before =
                        row_icons::items_text(&overlay.items, Some(&icons), |p| Some(p) == cold);
                    let after = row_icons::items_text(&overlay.items, Some(&icons), |p| p == new);
                    let change = icon_change(Some(&overlay), Some(&icons), new, cold);
                    let visible = icons
                        .iter()
                        .flatten()
                        .any(|p| p == new || Some(p.as_str()) == cold);
                    assert_eq!(change.redraw, visible);
                    assert_eq!(change.text, before != after);
                }
            }
        }
        assert_eq!(
            icon_change(Some(&overlay), None, "browser", None),
            IconChange::default()
        );
        assert_eq!(
            icon_change(None, Some(&icons), "browser", None),
            IconChange::default()
        );
        icons[1] = None;
        overlay.switcher = Some(Default::default());
        let switch = icon_change(Some(&overlay), Some(&icons), "browser", None);
        assert!(switch.redraw && switch.text);
    }

    #[test]
    fn icon_changes_preserve_the_hub_cover_placeholder() {
        use panel::hub::{HubGrid, Role, Tile, Transport};
        let controls = Transport {
            playing: true,
            previous: true,
            next: true,
            multiple: false,
            position: None,
            time_width: 0.,
            progress: None,
            button: 28.,
        };
        let grid = HubGrid::results(
            vec![Tile::new(Role::Media(controls), "Player", "Playing")],
            [1024., 768.],
            1.,
            16.,
        )
        .unwrap();
        let overlay = SystemUiOverlay {
            control_center: true,
            items: vec!["Player".into()],
            hub_grid: Some(std::sync::Arc::new(grid)),
            ..Default::default()
        };
        let icons = [Some("cover".into())];
        let change = icon_change(Some(&overlay), Some(&icons), "cover", None);
        assert!(change.redraw && change.text);
    }

    #[test]
    fn filmstrip_labels_refit_on_selection_but_not_countdown_ticks() {
        use crate::backend::api::{LayoutFilmCell, LayoutFilmstrip};
        let old = SystemUiOverlay {
            filmstrip: Some(LayoutFilmstrip {
                cells: vec![LayoutFilmCell::default(); 13],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut new = old.clone();
        new.filmstrip.as_mut().unwrap().countdown = 0.8;
        assert!(!invalidations(Some(&old), Some(&new), false).0);
        new.filmstrip.as_mut().unwrap().selected = 4;
        assert!(invalidations(Some(&old), Some(&new), false).0);
    }

    #[test]
    fn workspace_text_refits_on_grid_shape_changes_only() {
        use crate::backend::api::{TagsGrid, TagsGridCell};

        let old = SystemUiOverlay {
            title: "Workspaces".into(),
            hint: "Arrows  select    Tab  occupied".into(),
            tags_grid: Some(TagsGrid {
                cells: vec![TagsGridCell::default(); 9],
                cols: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut new = old.clone();
        let changed = |ui: &SystemUiOverlay| invalidations(Some(&old), Some(ui), false).0;
        let grid = new.tags_grid.as_mut().unwrap();
        grid.selected = 1;
        grid.cells[1].summary.application = Some("Notes".into());
        assert!(!changed(&new));
        new.tags_grid.as_mut().unwrap().cols = 4;
        assert!(changed(&new));
        let grid = new.tags_grid.as_mut().unwrap();
        grid.cols = 3;
        grid.cells.push(TagsGridCell::default());
        assert!(changed(&new));
    }

    #[test]
    fn scrolling_an_editable_query_only_replaces_its_own_texture() {
        use crate::backend::api::SystemUiQueryCursor;
        let query = "wide 搜索 ".repeat(28);
        let mut overlay = SystemUiOverlay {
            query_prompt: Some("Search"),
            query: Some(query.clone()),
            items: vec!["Result".into()],
            ..Default::default()
        };
        let mut positions = QueryLayout::default();
        let viewport = [0., 0., 600., 480.];
        let first = updates(
            &overlay,
            viewport,
            1.5,
            None,
            |_| false,
            (true, true),
            &mut positions,
        )
        .find(|(slot, _)| *slot == 1)
        .unwrap()
        .1;
        assert!(positions.nearest(0.).unwrap() > 0);
        for (byte, scroll) in [
            (query.len() - 1, false),
            (0, true),
            (2, false),
            (query.len(), true),
        ] {
            let old = overlay.clone();
            overlay.query_cursor = Some(SystemUiQueryCursor {
                anchor: query.len(),
                caret: byte,
            });
            let dirty = invalidations(Some(&old), Some(&overlay), false);
            assert_eq!(dirty, (false, false));
            assert_eq!(positions.needs_scroll(&overlay), scroll);
            let uploaded: Vec<_> = updates(
                &overlay,
                viewport,
                1.5,
                None,
                |_| panic!("list lookup while moving the cursor"),
                dirty,
                &mut positions,
            )
            .collect();
            assert!(!positions.needs_scroll(&overlay));
            if scroll {
                assert_eq!(uploaded.len(), 1);
                let (slot, (data, w, h)) = &uploaded[0];
                assert_eq!((*slot, *w, *h), (1, first.1, first.2));
                assert_eq!(data == &first.0, byte == query.len());
            } else {
                assert!(uploaded.is_empty());
            }
        }
    }

    #[test]
    fn selected_span_and_query_pointer_share_the_rasterized_text_origin() {
        use crate::backend::api::{SystemUiHitTarget as Target, SystemUiQueryCursor};
        let layout = PanelContents {
            query_field: Some([20., 20., 400., 42.]),
            query_text: Some([32., 28.]),
            ..Default::default()
        };
        let overlay = SystemUiOverlay {
            query_prompt: Some("Search"),
            query: Some(" Wi  e\u{301}文 ".into()),
            query_cursor: Some(SystemUiQueryCursor {
                anchor: 5,
                caret: 1,
            }),
            ..Default::default()
        };
        let style = panel::ControlStyle {
            ui: ui_theme::palette(),
            accent: [0.1, 0.4, 0.9, 1.],
            opacity: 1.,
        };
        for scale in [1., 1.5, 2., 4.] {
            let mut line = QueryLayout::default();
            let (_, w, h) = line.rasterize(&overlay, "Sans", 16., scale, 360, [255; 4]);
            let dims = (w as f32 / scale, h as f32 / scale);
            let mut clock = CaretClock::default();
            let field = SearchField::new(
                &layout,
                &overlay,
                &style,
                dims,
                (18., 18.),
                &line,
                &mut clock,
            );
            assert!(field.clear && clock.next_wakeup(std::time::Instant::now()).is_none());
            let [x, y, width, height] = field.selection.unwrap().rect;
            assert_eq!(field.caret.unwrap().rect[0], x);
            assert!(width > 0. && height > 0.);
            let geometry = panel::HitGeometry::new([0., 0., 450., 100.], &layout, 0)
                .with_query_clear(field.clear);
            let hit =
                |x: f32| geometry.target(x as f64, (y + height / 2.) as f64, Some(&overlay), &line);
            assert_eq!(hit(x), Target::QueryAt(1));
            assert_eq!(hit(x + width), Target::QueryAt(5));
            assert_eq!(hit(21.), Target::QueryAt(0));
            assert_eq!(
                hit(350.),
                Target::QueryAt(overlay.query.as_ref().unwrap().len())
            );
            let [cx, _, cw, _] = panel::query_clear_rect(layout.query_field.unwrap()).unwrap();
            assert_eq!(hit(cx + cw / 2.), Target::QueryClear);
        }
    }

    #[test]
    fn compact_search_keeps_keyboard_focus_and_exposes_only_painted_clear_targets() {
        use crate::backend::api::{SystemUiHitTarget as Target, SystemUiQueryCursor};
        use ui_theme::UiTheme;
        use xbar_core::components::Interaction;
        for (width, can_clear, theme) in [
            (100., false, UiTheme::Glass),
            (190., true, UiTheme::GlassDark),
            (320., true, UiTheme::Paper),
        ] {
            let style = panel::ControlStyle {
                ui: theme.palette(),
                accent: [0.1, 0.4, 0.9, 1.],
                opacity: 1.,
            };
            for scale in [1., 1.25, 1.5, 2., 4.] {
                let mut clock = CaretClock::default();
                let mut line = QueryLayout::default();
                let mut previous = None;
                for filled in [true, false] {
                    let overlay = SystemUiOverlay {
                        query: Some(if filled {
                            "A".repeat(80)
                        } else {
                            String::new()
                        }),
                        query_prompt: Some("Search"),
                        query_cursor: filled.then_some(SystemUiQueryCursor {
                            anchor: 40,
                            caret: 40,
                        }),
                        ..Default::default()
                    };
                    let sections: Vec<_> = rasterize(
                        &overlay,
                        [0., 0., width, 360.],
                        scale,
                        None,
                        |_| false,
                        &mut line,
                    )
                    .collect();
                    let dims =
                        |i: usize| (sections[i].1 as f32 / scale, sections[i].2 as f32 / scale);
                    let sizes = panel::SectionSizes {
                        query: (
                            field_width(&overlay, dims(1).0, dims(TRAILING).0),
                            dims(1).1,
                        ),
                        ..Default::default()
                    };
                    let (w, h) = panel::target_size(&sizes, width, 0.);
                    let card = [0., 0., w, h];
                    let layout = panel::contents(card, &sizes, 0, None, None);
                    clock.reset_on_edit(previous.as_ref(), Some(&overlay));
                    let field = SearchField::new(
                        &layout,
                        &overlay,
                        &style,
                        dims(1),
                        dims(TRAILING),
                        &line,
                        &mut clock,
                    );
                    assert_eq!(field.clear, filled && can_clear, "{width} {scale}");
                    assert!(clock.next_wakeup(std::time::Instant::now()).is_some());
                    let [caret, y, _, height] = field.caret.as_ref().unwrap().rect;
                    let geometry =
                        panel::HitGeometry::new(card, &layout, 0).with_query_clear(field.clear);
                    let hit = |x: f32| {
                        geometry.target(x.into(), (y + height / 2.).into(), Some(&overlay), &line)
                    };
                    let rect = panel::query_clear_rect(layout.query_field.unwrap()).unwrap();
                    let [cx, _, cw, _] = rect;
                    let hover = field.clear_control(&layout, &style, Interaction::Hover);
                    assert_eq!(
                        hover.map(|control| control.rect),
                        field.clear.then_some(rect)
                    );
                    assert_eq!(hit(cx + cw / 2.) == Target::QueryClear, field.clear);
                    if filled {
                        assert!(line.nearest(0.).unwrap() < line.nearest(dims(1).0).unwrap());
                        assert_eq!(hit(caret), Target::QueryAt(40));
                    } else {
                        assert_eq!(hit(caret), Target::Query);
                    }
                    previous = Some(overlay);
                }
            }
        }
    }

    #[test]
    fn field_hit_follows_the_visible_icon_including_during_opening() {
        let ui = ui_theme::palette();
        let style = panel::ControlStyle {
            ui,
            accent: [0.1, 0.4, 0.9, 1.0],
            opacity: 1.0,
        };
        let mut overlay = SystemUiOverlay {
            query_prompt: Some("Search"),
            query: Some("typed".into()),
            query_selected: true,
            ..Default::default()
        };
        let layout = PanelContents {
            query_field: Some([20.0, 20.0, 220.0, 40.0]),
            query_text: Some([32.0, 28.0]),
            ..Default::default()
        };
        let mut clock = CaretClock::default();
        let mut field = |overlay: &SystemUiOverlay, width, trailing| {
            let field = SearchField::new(
                &layout,
                overlay,
                &style,
                (width, 24.0),
                trailing,
                &QueryLayout::default(),
                &mut clock,
            );
            let blinking = clock.next_wakeup(std::time::Instant::now()).is_some();
            assert_eq!(
                blinking,
                overlay.query_prompt.is_some()
                    && !overlay.query_selected
                    && overlay.preview_focus.is_none()
            );
            field
        };
        let filled = field(&overlay, 140.0, (18.0, 18.0));
        assert!(filled.clear);
        assert_eq!(filled.trailing_pos, Some((215.0, 31.0)));
        assert_eq!(filled.caret.unwrap().rect[0], 172.0);
        assert!(!field(&overlay, 140.0, (0.0, 0.0)).clear);
        assert!(!field(&overlay, 180.0, (18.0, 18.0)).clear);
        overlay.preview_focus = Some(crate::backend::api::PreviewAction::Save);
        let focused = field(&overlay, 140.0, (18.0, 18.0));
        assert!(focused.caret.is_none());
        assert_eq!(focused.trailing_pos, filled.trailing_pos);
        assert!(focused.clear);
        overlay.preview_focus = None;
        overlay.query_selected = false;
        assert!(field(&overlay, 140.0, (18.0, 18.0)).caret.is_some());
        overlay.query = Some(String::new());
        let empty = field(&overlay, 16.0, (50.0, 20.0));
        assert!(!empty.clear);
        assert_eq!(empty.trailing_pos, Some((54.0, 30.0)));
        overlay.query = Some("not editable".into());
        overlay.query_prompt = None;
        let readonly = field(&overlay, 80.0, (0.0, 0.0));
        assert!(!readonly.clear && readonly.caret.is_none());
    }

    #[test]
    fn row_leading_tracks_available_space_and_ignores_the_scroll_guard() {
        let ui = ui_theme::palette();
        let mut overlay = SystemUiOverlay {
            items: vec!["Example".to_owned(); 12],
            title: "List".into(),
            query: Some(String::new()),
            hint: "Enter".into(),
            ..Default::default()
        };
        let roomy = row_pitch(&overlay, 900.0, 18.0, ui);
        let compact = row_pitch(&overlay, 520.0, 18.0, ui);
        assert!(roomy > compact && compact > 0.0);
        overlay.items.push("guard".into());
        overlay.list_viewport = Some(SystemUiListViewport {
            rows: 13,
            visible_rows: 12,
            fraction: 0.3,
        });
        assert_eq!(row_pitch(&overlay, 520.0, 18.0, ui), compact);
        overlay.locked = true;
        assert_eq!(row_pitch(&overlay, 900.0, 18.0, ui), 0.0);
    }

    #[test]
    fn password_field_and_two_actions_share_their_painted_hit_map() {
        use crate::backend::api::{PasswordPrompt, PromptAction};
        use panel::{FooterKind, Hit, HitGeometry};
        let style = panel::ControlStyle {
            ui: ui_theme::palette(),
            accent: [0.1, 0.4, 0.9, 1.0],
            opacity: 1.,
        };
        for (width, scale) in [(320., 1.), (540., 1.5), (800., 2.)] {
            for text in ["", "••••••••"] {
                let mut overlay = SystemUiOverlay {
                    title: "Join Wi-Fi  ·  Studio".into(),
                    password_prompt: Some(PasswordPrompt {
                        placeholder: "Enter Wi-Fi password",
                        submit: "Connect",
                    }),
                    query: Some(text.into()),
                    hint: "Enter connect    Esc cancel".into(),
                    ..Default::default()
                };
                let sections: Vec<_> = rasterize(
                    &overlay,
                    [0., 0., width, 360.],
                    scale,
                    None,
                    |_| false,
                    &mut QueryLayout::default(),
                )
                .collect();
                let dims = |i: usize| (sections[i].1 as f32 / scale, sections[i].2 as f32 / scale);
                let labels = std::array::from_fn(|i| dims(BUTTON_START + i));
                let footer = FooterKind::for_overlay(&overlay);
                assert_eq!(footer, FooterKind::Prompt);
                assert_eq!(labels[2], (0., 0.));
                let sizes = panel::SectionSizes {
                    title: dims(0),
                    query: (
                        field_width(&overlay, dims(1).0, dims(TRAILING).0),
                        dims(1).1,
                    ),
                    items: dims(2),
                    hint: footer.size(labels).unwrap(),
                    row_icons: 0.,
                };
                let (w, h) = panel::target_size(&sizes, width, 0.);
                let card = [0., 0., w, h];
                let layout = panel::contents(card, &sizes, 0, None, None);
                let mut clock = CaretClock::default();
                let field = SearchField::new(
                    &layout,
                    &overlay,
                    &style,
                    dims(1),
                    dims(TRAILING),
                    &QueryLayout::default(),
                    &mut clock,
                );
                assert!(
                    clock.next_wakeup(std::time::Instant::now()).is_some()
                        && field.trailing_pos.is_some()
                );
                assert_eq!(field.clear, !text.is_empty());
                let buttons = footer.layout(card, &layout, labels).unwrap();
                assert!(buttons.positions(labels)[2].is_none());
                let hits = HitGeometry::new(card, &layout, 0)
                    .with_footer_buttons(Some(buttons))
                    .with_query_clear(field.clear);
                assert!(!hits.has_preview_buttons());
                let [x, y, w, h] = panel::query_clear_rect(layout.query_field.unwrap()).unwrap();
                assert_eq!(
                    hits.hit_test((x + w / 2.).into(), (y + h / 2.).into()),
                    if text.is_empty() {
                        Hit::Query
                    } else {
                        Hit::QueryClear
                    }
                );
                let controls: Vec<_> = buttons.controls(&style, Default::default()).collect();
                assert_eq!(controls.len(), 2);
                for (control, action) in controls
                    .iter()
                    .zip([PromptAction::Cancel, PromptAction::Submit])
                {
                    let [x, y, w, h] = control.rect;
                    assert_eq!(
                        hits.hit_test((x + w / 2.).into(), (y + h / 2.).into()),
                        Hit::Prompt(action)
                    );
                    assert_eq!(
                        hits.hit_test((x + w).into(), (y + h / 2.).into()),
                        Hit::Panel
                    );
                }
                let previous = overlay.clone();
                overlay.password_prompt = None;
                assert!(invalidations(Some(&previous), Some(&overlay), false).0);
                assert_eq!(FooterKind::for_overlay(&overlay), FooterKind::None);
            }
        }
    }

    #[test]
    fn field_icon_scales_without_reserving_space_in_an_empty_query() {
        let mut overlay = SystemUiOverlay {
            query: Some("fire".into()),
            query_prompt: Some("Find apps"),
            ..Default::default()
        };
        for scale in [1.0, 1.5, 2.0] {
            let sections: Vec<_> = rasterize(
                &overlay,
                [0.0, 0.0, 800.0, 600.0],
                scale,
                None,
                |_| false,
                &mut QueryLayout::default(),
            )
            .collect();
            assert_eq!(sections.len(), DETAIL_START);
            let (rgba, width, height) = &sections[TRAILING];
            assert_eq!(*width, (18.0 * scale) as u32);
            assert_eq!(width, height);
            assert!(rgba.chunks_exact(4).any(|p| p[3] > 0));
            assert_eq!(rgba[3], 0);
        }
        let typed = field_width(&overlay, 65.0, 18.0);
        assert_eq!(
            field_width(&overlay, 480.0, 18.0),
            480.0 + panel::QUERY_CLEAR_SLOT
        );
        overlay.query = Some(String::new());
        assert_eq!(field_width(&overlay, 15.0, 60.0), typed);
        assert_eq!(field_width(&overlay, 420.0, 60.0), 486.0);
        overlay.locked = true;
        assert_eq!(
            rasterize(
                &overlay,
                [0.0, 0.0, 800.0, 600.0],
                1.0,
                None,
                |_| false,
                &mut QueryLayout::default()
            )
            .nth(TRAILING)
            .unwrap()
            .1,
            0
        );
    }
}
