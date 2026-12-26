//! Shared capture-selection veil geometry.
//!
//! Screenshot snap preview and the recording crop cue both want the same
//! "premium" language: darken everything outside the pick, leave the pick
//! itself clear (or lightly tinted), and draw a blue outline. The four
//! outside rectangles are computed here so X11 and Wayland cannot drift.

use crate::backend::compositor_common::ui_theme;
use smallvec::{SmallVec, smallvec};

type VeilRect = (f32, f32, f32, f32);

/// Outside scrim colour — the theme scrim's hue at a pick-isolation alpha.
#[must_use]
pub(crate) fn capture_scrim() -> [f32; 4] {
    ui_theme::palette().capture_scrim()
}

/// Soft wash inside the pick so it still reads as selected.
#[must_use]
pub(crate) fn capture_hole_wash() -> [f32; 4] {
    ui_theme::palette().capture_accent()
}
/// Corner radius of the clear hole and of the outline that names it.
pub(crate) const CAPTURE_HOLE_RADIUS: f32 = 8.0;
/// Stroke of the hole's outline, in pixels.
pub(crate) const CAPTURE_OUTLINE_WIDTH: f32 = 2.5;
/// Edge of a resize handle drawn on the hole.
pub(crate) const CAPTURE_HANDLE_SIZE: f32 = 10.0;

/// Corner radius that still fits `hole`. An 8px radius on a 12px pick used
/// to invert the rounded-rect shader.
#[must_use]
pub(crate) fn hole_radius(w: f32, h: f32) -> f32 {
    let cap = w.min(h);
    if !(cap.is_finite() && cap > 0.0) {
        return 0.0;
    }
    CAPTURE_HOLE_RADIUS.min(cap * 0.25)
}

/// Outline stroke that stays thinner than the pick.
#[must_use]
pub(crate) fn outline_width(w: f32, h: f32) -> f32 {
    let cap = w.min(h);
    if !(cap.is_finite() && cap > 0.0) {
        return 0.0;
    }
    CAPTURE_OUTLINE_WIDTH
        .min(cap * 0.12)
        .max(1.0)
        .min(cap * 0.5)
}

/// Four screen-space rects `(x, y, w, h)` covering everything except `hole`.
/// Degenerate / off-screen holes yield a single full-screen scrim.
#[must_use]
pub(crate) fn outside_dim_rects(
    screen_w: f32,
    screen_h: f32,
    hole: (f32, f32, f32, f32),
) -> SmallVec<[VeilRect; 4]> {
    let (hx, hy, hw, hh) = hole;
    if screen_w <= 0.0 || screen_h <= 0.0 {
        return SmallVec::new();
    }
    if hw <= 0.0 || hh <= 0.0 {
        return smallvec![(0.0, 0.0, screen_w, screen_h)];
    }

    let left = hx.clamp(0.0, screen_w);
    let right = (hx + hw).clamp(0.0, screen_w);
    let top = hy.clamp(0.0, screen_h);
    let bottom = (hy + hh).clamp(0.0, screen_h);
    if right <= left || bottom <= top {
        return smallvec![(0.0, 0.0, screen_w, screen_h)];
    }

    let mut rects = SmallVec::new();
    if top > 0.0 {
        rects.push((0.0, 0.0, screen_w, top));
    }
    if bottom < screen_h {
        rects.push((0.0, bottom, screen_w, screen_h - bottom));
    }
    if left > 0.0 {
        rects.push((0.0, top, left, bottom - top));
    }
    if right < screen_w {
        rects.push((right, top, screen_w - right, bottom - top));
    }
    rects
}

/// Eight resize-handle rects around `hole`: corners then edge midpoints,
/// clockwise from the top-left. Empty when the hole is degenerate. On a
/// hole smaller than eight full-size handles, the squares shrink so they
/// no longer sit on top of each other; below a few pixels they drop out
/// rather than becoming untouchable specks.
#[must_use]
pub(crate) fn handle_rects(hole: (f32, f32, f32, f32)) -> SmallVec<[VeilRect; 8]> {
    let (x, y, w, h) = hole;
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return SmallVec::new();
    }
    let s = handle_size(w, h);
    if s <= 0.0 {
        return SmallVec::new();
    }
    let half = s * 0.5;
    // Mid-edge grips need a clear gap from the corners; otherwise they
    // land on the same pixels as a corner and steal the first hit.
    let mut handles = SmallVec::new();
    let midpoints = w >= 2.5 * s && h >= 2.5 * s;
    let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
    for (i, (hx, hy)) in corners.iter().copied().enumerate() {
        handles.push((hx - half, hy - half, s, s));
        if midpoints {
            let (nx, ny) = corners[(i + 1) % corners.len()];
            handles.push((
                hx + (nx - hx) * 0.5 - half,
                hy + (ny - hy) * 0.5 - half,
                s,
                s,
            ));
        }
    }
    handles
}

/// As [`handle_rects`], then clipped to the output so a pick flush with the
/// edge does not paint grips off-screen. Handles that shrink below 2px drop.
#[must_use]
pub(crate) fn handle_rects_on_output(
    hole: (f32, f32, f32, f32),
    screen_w: f32,
    screen_h: f32,
) -> SmallVec<[VeilRect; 8]> {
    if !(screen_w.is_finite() && screen_h.is_finite()) || screen_w <= 0.0 || screen_h <= 0.0 {
        return handle_rects(hole);
    }
    handle_rects(hole)
        .into_iter()
        .filter_map(|(x, y, w, h)| {
            let x0 = x.max(0.0);
            let y0 = y.max(0.0);
            let x1 = (x + w).min(screen_w);
            let y1 = (y + h).min(screen_h);
            let nw = x1 - x0;
            let nh = y1 - y0;
            (nw >= 2.0 && nh >= 2.0).then_some((x0, y0, nw, nh))
        })
        .collect()
}

#[must_use]
fn handle_size(w: f32, h: f32) -> f32 {
    let fitted = CAPTURE_HANDLE_SIZE.min(w / 3.0).min(h / 3.0);
    if fitted >= 4.0 {
        fitted
    } else {
        let corner = CAPTURE_HANDLE_SIZE.min(w * 0.45).min(h * 0.45);
        if corner >= 3.0 { corner } else { 0.0 }
    }
}

/// Which handle, if any, contains `(px, py)`. Interior of the hole that is
/// not on a handle is a miss — dragging there moves the pick, not a corner.
#[cfg(test)]
#[must_use]
fn handle_at(hole: (f32, f32, f32, f32), px: f32, py: f32) -> Option<usize> {
    handle_rects(hole)
        .into_iter()
        .position(|(x, y, w, h)| px >= x && px < x + w && py >= y && py < y + h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_rects_cover_everything_but_the_hole() {
        let rects = outside_dim_rects(100.0, 80.0, (20.0, 10.0, 30.0, 40.0));
        assert_eq!(
            rects.as_slice(),
            &[
                (0.0, 0.0, 100.0, 10.0),
                (0.0, 50.0, 100.0, 30.0),
                (0.0, 10.0, 20.0, 40.0),
                (50.0, 10.0, 50.0, 40.0),
            ]
        );
    }

    #[test]
    fn empty_hole_dims_the_whole_screen() {
        assert_eq!(
            outside_dim_rects(100.0, 80.0, (10.0, 10.0, 0.0, 20.0)).as_slice(),
            &[(0.0, 0.0, 100.0, 80.0)]
        );
    }

    #[test]
    fn hole_flush_with_edges_drops_empty_sides() {
        let rects = outside_dim_rects(100.0, 80.0, (0.0, 0.0, 100.0, 40.0));
        assert_eq!(rects.as_slice(), &[(0.0, 40.0, 100.0, 40.0)]);
    }

    #[test]
    fn handles_sit_on_the_hole_corners_and_edges() {
        let hole = (20.0, 10.0, 40.0, 30.0);
        let handles = handle_rects(hole);
        assert_eq!(handles.len(), 8);
        assert_eq!(handles[0], (15.0, 5.0, 10.0, 10.0));
        assert_eq!(handles[2], (55.0, 5.0, 10.0, 10.0));
        assert_eq!(handle_at(hole, 20.0, 10.0), Some(0));
        assert_eq!(
            handle_at(hole, 40.0, 25.0),
            None,
            "interior is not a handle"
        );
        assert!(handle_rects((0.0, 0.0, 0.0, 10.0)).is_empty());
        let _ = (CAPTURE_HOLE_RADIUS, CAPTURE_OUTLINE_WIDTH);
    }

    #[test]
    fn tiny_holes_shrink_handles_instead_of_stacking_them() {
        let hole = (10.0, 10.0, 16.0, 16.0);
        let handles = handle_rects(hole);
        assert!(!handles.is_empty());
        let s = handles[0].2;
        assert!(s < CAPTURE_HANDLE_SIZE);
        assert!(s >= 3.0);
        for (i, a) in handles.iter().enumerate() {
            for (j, b) in handles.iter().enumerate() {
                if i >= j {
                    continue;
                }
                let (ax, ay, aw, ah) = *a;
                let (bx, by, bw, bh) = *b;
                let overlap = ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by;
                assert!(!overlap, "handle {i} overlaps {j}");
            }
        }
        assert!(handle_rects((0.0, 0.0, 2.0, 2.0)).is_empty());
    }

    #[test]
    fn tiny_holes_shrink_radius_and_outline() {
        assert_eq!(hole_radius(200.0, 120.0), CAPTURE_HOLE_RADIUS);
        assert_eq!(outline_width(200.0, 120.0), CAPTURE_OUTLINE_WIDTH);
        let r = hole_radius(12.0, 10.0);
        assert!(r < CAPTURE_HOLE_RADIUS);
        assert!(r <= 10.0 * 0.25);
        let o = outline_width(12.0, 10.0);
        assert!(o <= 10.0 * 0.5);
        assert!(o >= 1.0);
        assert_eq!(hole_radius(0.0, 10.0), 0.0);
    }

    #[test]
    fn handles_on_the_output_edge_stay_on_screen() {
        let hole = (0.0, 0.0, 40.0, 30.0);
        let raw = handle_rects(hole);
        assert!(raw.iter().any(|(x, y, ..)| *x < 0.0 || *y < 0.0));
        let clipped = handle_rects_on_output(hole, 100.0, 80.0);
        assert!(!clipped.is_empty());
        for (x, y, w, h) in clipped {
            assert!(x >= 0.0 && y >= 0.0);
            assert!(x + w <= 100.0 + 1e-3);
            assert!(y + h <= 80.0 + 1e-3);
            assert!(w >= 2.0 && h >= 2.0);
        }
    }

    fn scrim_covers(rect: (f32, f32, f32, f32), x: f32, y: f32) -> bool {
        let (rx, ry, rw, rh) = rect;
        x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }

    #[test]
    fn scrim_tiles_cover_wide_desktops_once_at_fractional_and_clipped_seams() {
        let screen_w = 7680.0;
        let screen_h = 2160.0;
        for hole in [
            (2200.0, 300.0, 1200.0, 900.0),
            (2200.25, 300.5, 1200.5, 900.25),
            (-200.25, 300.5, 1200.5, 900.25),
            (7000.25, -100.5, 1200.5, 900.25),
            (2200.25, 1900.5, 1200.5, 900.25),
            (8000.0, 300.0, 1200.0, 900.0),
            (-100.0, -100.0, 8000.0, 2400.0),
        ] {
            let tiles = outside_dim_rects(screen_w, screen_h, hole);
            for y in [
                0.5,
                screen_h - 0.5,
                hole.1 - 0.5,
                hole.1,
                hole.1 + 0.5,
                hole.1 + hole.3 - 0.5,
                hole.1 + hole.3,
                hole.1 + hole.3 + 0.5,
            ] {
                if !(0.0..screen_h).contains(&y) {
                    continue;
                }
                for pixel_x in 0..screen_w as u32 {
                    let x = pixel_x as f32 + 0.5;
                    let owners = tiles
                        .iter()
                        .filter(|&&rect| scrim_covers(rect, x, y))
                        .count();
                    let expected = usize::from(!scrim_covers(hole, x, y));
                    assert_eq!(owners, expected, "hole={hole:?}, sample=({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn border_aa_explains_the_bright_scrim_seams() {
        // At the last/first pixel centre of adjacent integer-aligned tiles,
        // radius-zero SDF distance is -0.5. The old border shader therefore
        // reduced scrim alpha even though raster coverage has exactly one
        // owner. Fractional edges can bring a sample even closer to zero.
        let scrim_alpha = 0.52_f32;
        for distance in [-0.5_f32, -0.25, 0.0] {
            let t = ((distance + 1.0) * 0.5).clamp(0.0, 1.0);
            let border_mask = 1.0 - t * t * (3.0 - 2.0 * t);
            let old_alpha = scrim_alpha * border_mask;
            let solid_alpha = scrim_alpha;
            assert!(old_alpha < solid_alpha);
            // On a white desktop a black scrim's missing alpha appears as
            // a bright line, even when the scrim rectangles do not overlap.
            assert!(1.0 - old_alpha > 1.0 - solid_alpha);
        }
    }

    #[test]
    fn both_scrim_shaders_have_an_explicit_solid_path_before_unchanged_border_aa() {
        for (source, rgb) in [
            (
                include_str!("../x11/compositor/common/shaders.rs"),
                "u_border_color.rgb",
            ),
            (include_str!("../wayland_udev/compositor/shaders.rs"), "rgb"),
        ] {
            let shader = source
                .split("pub const BORDER_FRAGMENT_SHADER")
                .nth(1)
                .unwrap()
                .split("\"#;")
                .next()
                .unwrap();
            assert!(shader.contains("uniform bool  u_solid_fill;"));
            let solid = shader.find("if (u_solid_fill) {").unwrap();
            let glow = shader.find("if (u_border_width < 0.0)").unwrap();
            assert!(solid < glow);
            assert!(shader[solid..glow].contains(&format!(
                "frag_color = vec4({rgb} * u_border_color.a, u_border_color.a);"
            )));
            assert!(shader[solid..glow].contains("return;"));
            assert!(shader[glow..].contains("float outer = 1.0 - smoothstep(-1.0, 1.0, dist);"));
            assert!(
                shader[glow..]
                    .contains("float inner = 1.0 - smoothstep(-1.0, 1.0, dist + u_border_width);")
            );
        }
    }

    #[test]
    fn capture_veil_restores_border_aa_before_hole_outline_and_later_draws() {
        for (source, enable, disable) in [
            (
                include_str!("../x11/compositor/expose.rs"),
                "uniform_1_i32(self.border_uniforms.solid_fill.as_ref(),1)",
                "uniform_1_i32(self.border_uniforms.solid_fill.as_ref(),0)",
            ),
            (
                include_str!("../wayland_udev/compositor/expose.rs"),
                "Uniform1i(self.border_uniforms.solid_fill,1)",
                "Uniform1i(self.border_uniforms.solid_fill,0)",
            ),
        ] {
            let veil = source
                .split("fn render_capture_veil(")
                .nth(1)
                .unwrap()
                .split("\n    ///")
                .next()
                .unwrap();
            let compact: String = veil.chars().filter(|c| !c.is_whitespace()).collect();
            let enabled = compact.find(enable).unwrap();
            let tiles = compact.find("inoutside_dim_rects(").unwrap();
            let disabled = compact.find(disable).unwrap();
            let hole = compact.find("::hole_radius(").unwrap();
            let outline = compact.find("::outline_width(").unwrap();
            assert!(enabled < tiles && tiles < disabled);
            assert!(disabled < hole && hole < outline);
            assert!(!compact[enabled..disabled].contains("return;"));
            assert_eq!(compact.matches(enable).count(), 1);
            assert_eq!(compact.matches(disable).count(), 1);
        }
    }
}
