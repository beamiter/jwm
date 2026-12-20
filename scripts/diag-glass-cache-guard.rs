//! Isolated model: this never participates in rendering. Inputs for a
//! future renderer integration must prove the provenance described here.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect([i64; 4]);

impl Rect {
    fn within(self, size: [u32; 2]) -> bool {
        let [x, y, right, bottom] = self.0;
        x >= 0 && y >= 0 && right > x && bottom > y
            && right <= i64::from(size[0]) && bottom <= i64::from(size[1])
    }

    fn expanded(self, [mx, my]: [i64; 2]) -> Self {
        let [x, y, right, bottom] = self.0;
        Self([x - mx, y - my, right + mx, bottom + my])
    }

    fn intersects(self, other: Self) -> bool {
        let [x, y, right, bottom] = self.0;
        let [ox, oy, oright, obottom] = other.0;
        x < oright && ox < right && y < obottom && oy < bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proof {
    /// Exact owned post-scrim texture write, never temporary blur storage.
    copy_serial: u64,
    /// Must cover transforms, clipping, source surface identity, output,
    /// all earlier cosmetic passes, lock, theme, geometry and settled state.
    scene_generation: u64,
    /// Ordered damage stream. Gaps or unacknowledged events are not Exact.
    damage_generation: u64,
}

enum Coverage<'a> {
    Unknown,
    Exact { from: u64, through: u64, rects: &'a [Rect] },
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Reuse,
    Recapture,
}

/// A conservative half-open influence bound. This is for the untransformed
/// same-size X11 capture, LINEAR and CLAMP_TO_EDGE, shader offsets unchanged.
/// D: 0.5 texel offset + <1 texel interpolation per source;
/// U: 1 texel offset + <1 texel interpolation per source;
/// glass: refraction + 0.6 px + <1 first-level texel and outward slack.
fn reach(full: [u32; 2], levels: &[[u32; 2]], refraction: f64) -> Option<[i64; 2]> {
    if levels.is_empty() || levels.len() > 6 || full.contains(&0)
        || !refraction.is_finite() || !(0.0..=64.0).contains(&refraction)
    {
        return None;
    }
    let mut expected = full;
    for &level in levels {
        expected = expected.map(|d| (d / 2).max(1));
        if level != expected {
            return None;
        }
    }
    let axis = |n: usize| {
        let scale = |d: u32| f64::from(full[n]) / f64::from(d);
        let down = 1.5 * (1.0 + levels[..levels.len() - 1].iter()
            .map(|d| scale(d[n])).sum::<f64>());
        let up = 2.0 * levels[1..].iter().map(|d| scale(d[n])).sum::<f64>();
        (2.0 + refraction + 0.6 + scale(levels[0][n]) + down + up).ceil() as i64
    };
    Some([axis(0), axis(1)])
}

fn decide(
    prior: Option<Proof>,
    current: Option<Proof>,
    panel: Rect,
    full: [u32; 2],
    levels: &[[u32; 2]],
    refraction: f64,
    coverage: Coverage<'_>,
) -> Decision {
    let (Some(prior), Some(current)) = (prior, current) else {
        return Decision::Recapture;
    };
    let Coverage::Exact { from, through, rects } = coverage else {
        return Decision::Recapture;
    };
    if prior.copy_serial == 0 || prior.copy_serial != current.copy_serial
        || prior.scene_generation != current.scene_generation
        || from != prior.damage_generation || through != current.damage_generation
        || through <= from || rects.is_empty() || rects.len() > 64
        || !panel.within(full)
    {
        return Decision::Recapture;
    }
    let Some(padding) = reach(full, levels, refraction) else {
        return Decision::Recapture;
    };
    let footprint = panel.expanded(padding);
    if rects.iter().any(|r| !r.within(full) || footprint.intersects(*r)) {
        Decision::Recapture
    } else {
        Decision::Reuse
    }
}

const FULL: [u32; 2] = [1280, 800];
const LEVELS: [[u32; 2]; 3] = [[640, 400], [320, 200], [160, 100]];
const PANEL: Rect = Rect([420, 12, 860, 649]);
const CORNER: Rect = Rect([5, 5, 69, 69]);
const OLD: Proof = Proof { copy_serial: 4, scene_generation: 26, damage_generation: 11 };
const LIVE: Proof = Proof { damage_generation: 14, ..OLD };

fn exact(rects: &[Rect]) -> Coverage<'_> {
    Coverage::Exact { from: OLD.damage_generation, through: LIVE.damage_generation, rects }
}
fn standard(coverage: Coverage<'_>) -> Decision {
    decide(Some(OLD), Some(LIVE), PANEL, FULL, &LEVELS, 11.5, coverage)
}

#[test]
fn support_has_real_axis_size_and_optical_reach() {
    assert_eq!(reach(FULL, &LEVELS, 11.5), Some([51, 51]));
    assert_eq!(reach([1279, 799], &[[639,399],[319,199],[159,99],[79,49],[39,24]], 11.5),
        Some([186, 187]));
    assert_eq!(reach(FULL, &[[641, 400]], 11.5), None);
    assert_eq!(reach(FULL, &LEVELS, f64::NAN), None);
    assert_eq!(reach(FULL, &[], 11.5), None);
}

#[test]
fn far_updates_can_skip_and_all_measured_nearby_regions_cannot() {
    assert_eq!(standard(exact(&[CORNER])), Decision::Reuse);
    for gap in [0, 8, 24, 48] {
        for rect in [
            Rect([356 - gap, 299, 420 - gap, 363]),
            Rect([860 + gap, 299, 924 + gap, 363]),
            Rect([608, 649 + gap, 672, 713 + gap]),
        ] {
            assert_eq!(standard(exact(&[CORNER, rect])), Decision::Recapture);
        }
    }
    assert_eq!(standard(exact(&[Rect([300, 299, 369, 363])])), Decision::Reuse);
    assert_eq!(standard(exact(&[Rect([300, 299, 370, 363])])), Decision::Recapture);
}

#[test]
fn unknown_damage_and_invalid_rectangles_are_not_reusable() {
    assert_eq!(standard(Coverage::Unknown), Decision::Recapture);
    assert_eq!(standard(exact(&[])), Decision::Recapture);
    assert_eq!(standard(exact(&[CORNER; 65])), Decision::Recapture);
    assert_eq!(standard(exact(&[Rect([1, 1, -1, -1])])), Decision::Recapture);
    assert_eq!(standard(Coverage::Exact { from: 12, through: 14, rects: &[CORNER] }),
        Decision::Recapture);
    assert_eq!(standard(Coverage::Exact { from: 11, through: 13, rects: &[CORNER] }),
        Decision::Recapture);
}

#[test]
fn content_replacement_or_visual_state_change_refuses_reuse() {
    for current in [
        None,
        Some(Proof { copy_serial: 5, ..LIVE }),
        Some(Proof { scene_generation: 27, ..LIVE }),
    ] {
        assert_eq!(decide(Some(OLD), current, PANEL, FULL, &LEVELS, 11.5,
                          exact(&[CORNER])), Decision::Recapture);
    }
    assert_eq!(decide(None, Some(LIVE), PANEL, FULL, &LEVELS, 11.5,
                      exact(&[CORNER])), Decision::Recapture);
    assert_eq!(decide(Some(OLD), Some(LIVE), Rect([0, 12, 9999, 80]), FULL, &LEVELS,
                      11.5, exact(&[CORNER])), Decision::Recapture);
}
