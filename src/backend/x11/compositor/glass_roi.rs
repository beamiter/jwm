//! Per-frame blur regions for the Control Center's X11 Glass draw.
//! Rectangles are half-open; texture indices use GL storage coordinates.
//! The input panel uses top-left screen coordinates.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Rect(pub(super) [u32; 4]);

impl Rect {
    fn valid(self, size: [u32; 2]) -> bool {
        let [x, y, x1, y1] = self.0;
        x1 > x && y1 > y && x1 <= size[0] && y1 <= size[1]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Plan {
    // First rect copies source scene, later ones fill targets of down passes.
    pub(super) down: Vec<Rect>,
    // Indexed by target level (0 = scene, unused).
    pub(super) up: Vec<Option<Rect>>,
    pub(super) copy: Rect,
}

fn project_axis(
    first: u32,
    end: u32,
    target: u32,
    source: u32,
    tap: f64,
    flip: bool,
) -> (u32, u32) {
    let (first, end) = if flip {
        (target - end, target - first)
    } else {
        (first, end)
    };
    let ratio = f64::from(source) / f64::from(target);
    let min = (f64::from(first) + 0.5) * ratio - 0.5 - tap;
    let max = (f64::from(end) - 0.5) * ratio - 0.5 + tap;
    let clamp = |n: f64| n.clamp(0.0, f64::from(source - 1)) as u32;
    // A full extra source texel on either side covers FP32 shader UV
    // rounding and interpolation support. Keep the shared sample grid.
    (clamp(min.floor() - 1.0), clamp(max.floor() + 2.0) + 1)
}

fn project(r: Rect, dst: [u32; 2], src: [u32; 2], tap: [f64; 2], flip: bool) -> Rect {
    let [x, y, right, bottom] = r.0;
    let x = project_axis(x, right, dst[0], src[0], tap[0], false);
    let y = project_axis(y, bottom, dst[1], src[1], tap[1], flip);
    Rect([x.0, y.0, x.1, y.1])
}

pub(super) fn plan(
    panel_top_left: Rect,
    framebuffer: [u32; 2],
    levels: &[[u32; 2]],
    refraction: f32,
) -> Option<Plan> {
    if levels.is_empty()
        || levels.len() > 6
        || !panel_top_left.valid(framebuffer)
        || framebuffer.iter().any(|&n| n == 0 || n > 32768)
        || !(0.0..=64.0).contains(&refraction)
    {
        return None;
    }
    let mut sizes = Vec::with_capacity(levels.len() + 1);
    sizes.push(framebuffer);
    for &level in levels {
        if level != sizes.last()?.map(|n| (n / 2).max(1)) {
            return None;
        }
        sizes.push(level);
    }
    let top = levels.len();
    let tap = [0, 1].map(|axis| {
        (f64::from(refraction) + 0.6) * f64::from(sizes[1][axis]) / f64::from(sizes[0][axis])
    });
    // The glass shader has already inverted physical frag Y when deriving UV.
    let copy = project(panel_top_left, sizes[0], sizes[1], tap, false);
    let mut needed = copy;
    let mut up = vec![None; top];
    for i in 1..top {
        up[i] = Some(needed);
        needed = project(needed, sizes[i], sizes[i + 1], [1.0; 2], true);
    }
    let mut down = vec![needed; top + 1];
    for i in (1..=top).rev() {
        needed = project(needed, sizes[i], sizes[i - 1], [0.5; 2], true);
        down[i - 1] = needed;
    }
    Some(Plan { down, up, copy })
}

/// Check whole quads, not only the row or the slider center.
pub(super) fn contains(outer: [f32; 4], inner: [f32; 4]) -> bool {
    let [x, y, w, h] = outer;
    let [ix, iy, iw, ih] = inner;
    outer.into_iter().chain(inner).all(f32::is_finite)
        && w > 0.0
        && h > 0.0
        && iw > 0.0
        && ih > 0.0
        && ix >= x
        && iy >= y
        && ix + iw <= x + w
        && iy + ih <= y + h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_actual_three_stage_shape_without_processing_the_whole_frame() {
        let sizes = [[1280, 800], [640, 400], [320, 200], [160, 100]];
        let p = plan(Rect([420, 12, 860, 649]), sizes[0], &sizes[1..], 11.5).unwrap();
        assert!(p.down.iter().zip(sizes).all(|(r, size)| r.valid(size)));
        assert_eq!(p.copy, p.up[1].unwrap());
        assert_eq!(p.down[0].0[3], 800);
        for (r, [w, h]) in p.down.iter().zip(sizes) {
            let [x, y, x1, y1] = r.0;
            assert!((x1 - x) * (y1 - y) * 2 < w * h);
        }
    }

    #[test]
    fn passes_cover_every_discrete_linear_sample_and_clamp_odd_dimensions() {
        let mut count = 0_u64;
        for src in 1..=31_u32 {
            for dst in 1..=31_u32 {
                for lo in 0..dst {
                    for hi in [lo + 1, (lo + 3).min(dst), dst] {
                        for flip in [false, true] {
                            for tap in [0.5, 1.0, 6.2] {
                                let (a, b) = project_axis(lo, hi, dst, src, tap, flip);
                                for j in lo..hi {
                                    let i = if flip { dst - 1 - j } else { j };
                                    for offset in [-tap, -tap / 2.0, 0.0, tap / 2.0, tap] {
                                        let x = (f64::from(i) + 0.5) * f64::from(src)
                                            / f64::from(dst)
                                            - 0.5
                                            + offset;
                                        for k in [x.floor(), x.floor() + 1.0] {
                                            let k = k.clamp(0.0, f64::from(src - 1)) as u32;
                                            assert!(
                                                (a..b).contains(&k),
                                                "{src} {dst} {lo} {hi} {flip} {tap}"
                                            );
                                            count += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(count > 100_000);
        println!("GLASS_ROI_AXIS_WITNESS samples={count}");
    }

    #[test]
    fn coverage_requires_the_entire_control_including_both_ends() {
        let outer = [420.0, 12.0, 440.0, 637.0];
        assert!(contains(outer, [420.0, 12.0, 440.0, 637.0]));
        assert!(contains(outer, [600.0, 510.0, 14.0, 14.0]));
        assert!(!contains(outer, [851.0, 510.0, 14.0, 14.0]));
        assert!(!contains(outer, [600.0, f32::NAN, 14.0, 14.0]));
        assert!(!contains(outer, [600.0, 510.0, -1.0, 14.0]));
    }

    #[test]
    fn invalid_footprint_and_unrecognized_chain_never_opt_in() {
        assert!(plan(Rect([0, 0, 1, 1]), [17, 19], &[[8, 9], [4, 4]], 8.0).is_some());
        assert!(plan(Rect([0, 0, 1, 1]), [17, 19], &[[9, 9]], 8.0).is_none());
        assert!(plan(Rect([0, 0, 0, 1]), [17, 19], &[[8, 9]], 8.0).is_none());
        assert!(plan(Rect([0, 0, 1, 1]), [17, 19], &[[8, 9]], f32::NAN).is_none());
    }
}
