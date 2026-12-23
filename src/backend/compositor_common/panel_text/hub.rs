//! One cached text surface for the entire Hub. The compositor paints the
//! stateful controls underneath and uploads media artwork independently.
pub(super) mod icons;

use super::{Bitmap, panel, ui_theme};
use panel::hub::{HubGrid, INSET, Role};

use super::surface::Surface;

pub(super) fn raster(
    grid: &HubGrid,
    desc: &str,
    size: f32,
    scale: f32,
    cover_loaded: bool,
) -> Bitmap {
    let Some(mut surface) = Surface::new(grid.size[0], grid.size[1], desc, scale) else {
        return Bitmap::default();
    };
    let ui = ui_theme::palette();
    let primary = ui.item_ink;
    let secondary = ui.hint_ink;
    let small = (size * 0.84).round().max(14.);
    for tile in &grid.tiles {
        let [x, y, w, h] = tile.rect;
        let center = y + h * 0.5;
        let mut left = x + INSET;
        let right = x + w - INSET;
        if let Some(icon) = tile.icon
            && w >= size * 13.
        {
            surface.put(icons::raster(icon, primary, scale), left, center);
            left += 28.;
        }
        match &tile.role {
            Role::Heading => {
                let text = surface.label(&tile.title, small, w, secondary);
                surface.put(text, x + 2., center);
            }
            Role::Route(key) => {
                surface.centered(icons::raster(*key, primary, scale), x + 24., center);
                let tx = x + 46.;
                let available = right - tx - 34.;
                let title = surface.label(&tile.title, size, available, primary);
                let sub = surface.label(&tile.status, small, available, secondary);
                // Keep both lines inside their own hit box. On compact
                // routes, retain live counts and status alongside the title.
                if (title.2 + sub.2) as f32 / scale + 2. > h {
                    let budget = available - title.1 as f32 / scale - 12.;
                    surface.put(title, tx, center);
                    if budget > small * 2. {
                        let status = surface.label(&tile.status, small, budget, secondary);
                        let sx = tx + available - status.1 as f32 / scale;
                        surface.put(status, sx, center);
                    }
                } else {
                    let shift = if sub.1 > 0 { (small + 3.) * 0.5 } else { 0. };
                    surface.put(title, tx, center - shift);
                    surface.put(sub, tx, center + (size + 3.) * 0.5);
                }
                let key = surface.label(&key.to_string(), small.min(17.), 22., primary);
                surface.centered(key, x + w - 24., center);
            }
            Role::Media(transport) => {
                let [ax, ay, aw, ah] = tile.art_frame([0.; 2]);
                if !cover_loaded {
                    surface.centered(
                        icons::raster('♪', primary, scale),
                        ax + aw / 2.,
                        ay + ah / 2.,
                    );
                }
                let start = x + transport.start(w);
                let tx = ax + aw + 12.;
                let available = start - transport.time_width - tx - 8.;
                let title = surface.label(&tile.title, size, available, primary);
                let sub = surface.label(&tile.status, small, available, secondary);
                let shift = if sub.1 > 0 { (small + 4.) * 0.5 } else { 0. };
                surface.put(title, tx, center - shift);
                surface.put(sub, tx, center + (size + 4.) * 0.5);
                if let Some(position) = &transport.position {
                    let clock = surface.label(position, small, transport.time_width, secondary);
                    surface.centered(clock, start - transport.time_width * 0.5, center - 3.);
                }
                let action = if transport.playing { 'Ⅱ' } else { '▶' };
                for (i, key) in ['<', action, '>', 'P', 'O'].into_iter().enumerate() {
                    if (i == 0 && !transport.previous)
                        || (i == 2 && !transport.next)
                        || (i > 2 && !transport.multiple)
                    {
                        continue;
                    }
                    let mark = if i < 3 {
                        icons::raster(key, primary, scale)
                    } else {
                        surface.label(&key.to_string(), small, transport.button, primary)
                    };
                    surface.centered(mark, start + (i as f32 + 0.5) * transport.button, center);
                }
            }
            Role::Switch(_) => {
                let title = surface.label(&tile.title, size, right - left - 44., primary);
                surface.put(title, left, center);
            }
            Role::Microphone(muted) => {
                let icon = if *muted { 'm' } else { 'M' };
                surface.put(icons::raster(icon, primary, scale), left, center);
                let title = surface.label(&tile.title, size, w * 0.4, primary);
                let tx = left + 26.;
                let value = surface.label(
                    &tile.status,
                    small,
                    right - tx - title.1 as f32 / scale - 10.,
                    secondary,
                );
                let vx = right - value.1 as f32 / scale;
                surface.put(title, tx, center);
                surface.put(value, vx, center);
            }
            Role::Session => {
                let text = surface.label(&tile.title, small, w - 12., primary);
                surface.centered(text, x + w * 0.5, center);
            }
            Role::Control | Role::Reading | Role::Slider => {
                let max = if tile.role == Role::Slider {
                    grid.rail[0] - INSET - 10.
                } else {
                    right - left
                };
                let title = surface.label(&tile.title, size, max, primary);
                let value = surface.label(
                    &tile.status,
                    small,
                    right - left - title.1 as f32 / scale - 10.,
                    secondary,
                );
                let value_x = right - value.1 as f32 / scale;
                surface.put(title, left, center);
                surface.put(value, value_x, center);
            }
        }
    }
    surface.image
}
