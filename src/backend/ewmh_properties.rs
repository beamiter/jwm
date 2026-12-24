//! Wire-independent EWMH conversions shared by the X11 backends and XWayland.
use super::api::{AllowedAction, IconData, StrutPartial};

pub(crate) const MAX_ICON_ITEMS_U32: u32 = 4 * 1024 * 1024;
pub(crate) const MAX_OPAQUE_REGION_ITEMS_U32: u32 = 1024 * 1024;

/// Each entry is a NUL-terminated UTF-8 string, including the last one.
pub(crate) fn desktop_names(names: &[&str]) -> Vec<u8> {
    names
        .iter()
        .flat_map(|name| name.bytes().chain([0]))
        .collect()
}

/// All tags share the same root coordinates and origin.
pub(crate) fn desktop_viewports(total: u32) -> Vec<u32> {
    vec![0; total as usize * 2]
}

pub(crate) fn workarea_values(areas: &[(i32, i32, u32, u32)]) -> Vec<u32> {
    areas
        .iter()
        .flat_map(|&(x, y, w, h)| [x as u32, y as u32, w, h])
        .collect()
}

#[derive(Clone, Copy)]
pub struct AllowedActionAtoms<A> {
    pub move_: A,
    pub resize: A,
    pub minimize: A,
    pub maximize_horz: A,
    pub maximize_vert: A,
    pub fullscreen: A,
    pub close: A,
    pub stick: A,
    pub above: A,
    pub below: A,
}

pub fn atom_for_allowed_action<A: Copy>(action: AllowedAction, atoms: AllowedActionAtoms<A>) -> A {
    match action {
        AllowedAction::Move => atoms.move_,
        AllowedAction::Resize => atoms.resize,
        AllowedAction::Minimize => atoms.minimize,
        AllowedAction::MaximizeHorz => atoms.maximize_horz,
        AllowedAction::MaximizeVert => atoms.maximize_vert,
        AllowedAction::Fullscreen => atoms.fullscreen,
        AllowedAction::Close => atoms.close,
        AllowedAction::Stick => atoms.stick,
        AllowedAction::Above => atoms.above,
        AllowedAction::Below => atoms.below,
    }
}

pub fn parse_strut_partial(values: &[u32]) -> Option<StrutPartial> {
    if values.len() < 12 {
        return None;
    }
    Some(StrutPartial {
        left: values[0],
        right: values[1],
        top: values[2],
        bottom: values[3],
        left_start_y: values[4],
        left_end_y: values[5],
        right_start_y: values[6],
        right_end_y: values[7],
        top_start_x: values[8],
        top_end_x: values[9],
        bottom_start_x: values[10],
        bottom_end_x: values[11],
    })
}

pub fn parse_strut(values: &[u32]) -> Option<StrutPartial> {
    if values.len() < 4 {
        return None;
    }
    Some(StrutPartial {
        left: values[0],
        right: values[1],
        top: values[2],
        bottom: values[3],
        ..Default::default()
    })
}

pub fn parse_icon_data(values: &[u32]) -> Option<Vec<IconData>> {
    let mut icons = Vec::new();
    let mut i = 0usize;
    while i + 2 <= values.len() {
        let width = values[i];
        let height = values[i + 1];
        i += 2;

        if width == 0 || height == 0 {
            break;
        }

        let pixel_count = (width as usize).checked_mul(height as usize)?;
        let rgba_bytes = pixel_count.checked_mul(4)?;
        if i + pixel_count > values.len() {
            break;
        }

        let mut data = Vec::with_capacity(rgba_bytes);
        for argb in &values[i..i + pixel_count] {
            let [b, g, r, a] = argb.to_le_bytes();
            data.extend_from_slice(&[r, g, b, a]);
        }
        icons.push(IconData {
            width,
            height,
            data,
        });
        i += pixel_count;
    }

    if icons.is_empty() { None } else { Some(icons) }
}

pub fn parse_opaque_region(values: &[u32]) -> Option<Vec<(i32, i32, u32, u32)>> {
    if values.len() < 4 || values.len() % 4 != 0 {
        return None;
    }
    let regions = values
        .chunks_exact(4)
        .map(|c| (c[0] as i32, c[1] as i32, c[2], c[3]))
        .collect::<Vec<_>>();
    if regions.is_empty() {
        None
    } else {
        Some(regions)
    }
}
