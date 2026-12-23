//! Compact stroked symbols rasterized once with the panel text.
use super::Bitmap;

fn segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let v = [b[0] - a[0], b[1] - a[1]];
    let t = (((p[0] - a[0]) * v[0] + (p[1] - a[1]) * v[1])
        / (v[0] * v[0] + v[1] * v[1]).max(0.001))
    .clamp(0., 1.);
    (p[0] - a[0] - t * v[0]).hypot(p[1] - a[1] - t * v[1])
}

pub(in crate::backend::compositor_common::panel_text) fn raster(
    shortcut: char,
    ink: [u8; 4],
    scale: f32,
) -> Bitmap {
    if !scale.is_finite() || !(1. ..=4.).contains(&scale) {
        return Default::default();
    }
    let mut lines = Vec::new();
    let mut circles = Vec::new();
    let mut path = |points: &[[f32; 2]]| {
        lines.extend(points.windows(2).map(|p| (p[0], p[1])));
    };
    match shortcut {
        'A' => {
            for x in [4., 12.] {
                for y in [4., 12.] {
                    path(&[[x, y], [x + 4., y], [x + 4., y + 4.], [x, y + 4.], [x, y]]);
                }
            }
        }
        'N' => {
            path(&[
                [4., 14.],
                [5.5, 12.],
                [5.5, 8.],
                [6.5, 5.5],
                [8., 4.],
                [12., 4.],
                [13.5, 5.5],
                [14.5, 8.],
                [14.5, 12.],
                [16., 14.],
                [4., 14.],
            ]);
            path(&[[8., 17.], [12., 17.]]);
            path(&[[10., 2.], [10., 4.]]);
        }
        'C' => {
            path(&[
                [7., 4.],
                [4.5, 4.],
                [4.5, 17.],
                [15.5, 17.],
                [15.5, 4.],
                [13., 4.],
            ]);
            path(&[[7., 3.], [13., 3.], [13., 6.], [7., 6.], [7., 3.]]);
            path(&[[7.5, 10.], [12.5, 10.]]);
            path(&[[7.5, 13.], [11., 13.]]);
        }
        'D' => {
            path(&[[4., 5.], [16., 5.], [16., 17.], [4., 17.], [4., 5.]]);
            path(&[[4., 9.], [16., 9.]]);
            path(&[[7., 3.], [7., 6.]]);
            path(&[[13., 3.], [13., 6.]]);
            circles.push(([8., 12.5], 0.6));
            circles.push(([12., 12.5], 0.6));
        }
        'W' => {
            path(&[[3.5, 4.], [16.5, 4.], [16.5, 16.], [3.5, 16.], [3.5, 4.]]);
            path(&[[4., 15.], [8., 10.], [11., 13.], [13., 11.], [16., 15.]]);
            circles.push(([12.5, 7.5], 1.2));
        }
        'T' => {
            path(&[
                [12., 17.],
                [8., 17.],
                [4.5, 14.],
                [3., 10.],
                [4.5, 6.],
                [8., 3.5],
                [12., 3.],
                [16., 5.],
                [17., 8.],
                [16., 10.],
                [12., 10.],
                [11., 12.],
                [13., 14.],
                [12., 17.],
            ]);
            for p in [[7., 7.], [11., 6.], [14., 7.]] {
                circles.push((p, 0.6));
            }
        }
        'R' => {
            path(&[[3., 4.], [17., 4.], [17., 13.], [3., 13.], [3., 4.]]);
            path(&[[10., 13.], [10., 17.]]);
            path(&[[6., 17.], [14., 17.]]);
        }
        'U' | '♪' => {
            path(&[[8., 14.], [8., 5.], [16., 3.], [16., 12.]]);
            path(&[[8., 8.], [16., 6.]]);
            circles.push(([5.8, 14.5], 2.));
            circles.push(([13.8, 12.5], 2.));
        }
        'V' => {
            path(&[[3., 5.], [17., 5.], [17., 15.], [3., 15.], [3., 5.]]);
            path(&[[8., 7.5], [12., 10.], [8., 12.5], [8., 7.5]]);
        }
        '<' => {
            path(&[[13., 5.], [7., 10.], [13., 15.], [13., 5.]]);
            path(&[[5., 5.], [5., 15.]]);
        }
        '>' => {
            path(&[[7., 5.], [13., 10.], [7., 15.], [7., 5.]]);
            path(&[[15., 5.], [15., 15.]]);
        }
        '▶' => {
            path(&[[6., 4.], [15., 10.], [6., 16.], [6., 4.]]);
        }
        'Ⅱ' => {
            path(&[[6., 5.], [8., 5.], [8., 15.], [6., 15.], [6., 5.]]);
            path(&[[12., 5.], [14., 5.], [14., 15.], [12., 15.], [12., 5.]]);
        }
        'M' | 'm' => {
            path(&[
                [7., 5.],
                [8., 3.],
                [12., 3.],
                [13., 5.],
                [13., 9.],
                [12., 11.],
                [8., 11.],
                [7., 9.],
                [7., 5.],
            ]);
            path(&[
                [4., 8.],
                [4., 10.],
                [6., 13.],
                [9., 14.],
                [11., 14.],
                [14., 13.],
                [16., 10.],
                [16., 8.],
            ]);
            path(&[[10., 14.], [10., 17.]]);
            path(&[[7., 17.], [13., 17.]]);
            if shortcut == 'm' {
                path(&[[3., 3.], [17., 17.]]);
            }
        }
        'G' => {
            path(&[[3., 4.], [17., 4.], [17., 16.], [3., 16.], [3., 4.]]);
            path(&[[6., 7.], [9., 10.], [6., 13.]]);
            path(&[[11., 13.], [14., 13.]]);
        }
        _ => return Default::default(),
    }
    let side = (20. * scale).round() as u32;
    let mut rgba = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let p = [(x as f32 + 0.5) / scale, (y as f32 + 0.5) / scale];
            let mut d = f32::INFINITY;
            for &(a, b) in &lines {
                d = d.min(segment(p, a, b) - 0.7);
            }
            for &(center, r) in &circles {
                d = d.min(((p[0] - center[0]).hypot(p[1] - center[1]) - r).abs() - 0.7);
            }
            let alpha = (0.5 - d * scale).clamp(0., 1.);
            rgba.extend_from_slice(&[
                ink[0],
                ink[1],
                ink[2],
                (ink[3] as f32 * alpha).round() as u8,
            ]);
        }
    }
    (rgba, side, side)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols_have_distinct_bounded_coverage_at_all_densities() {
        for scale in [1., 1.25, 1.5, 2., 4.] {
            let mut masks = Vec::new();
            for key in [
                'A', 'N', 'C', 'D', 'W', 'T', 'R', 'U', 'V', 'G', 'M', 'm', '<', '>', '▶', 'Ⅱ',
            ] {
                let (pixels, w, h) = raster(key, [17, 32, 64, 200], scale);
                assert_eq!(w, h);
                assert_eq!(pixels.len(), (w * h * 4) as usize);
                let mask: Vec<_> = pixels.chunks_exact(4).map(|p| p[3]).collect();
                assert!(mask.iter().filter(|a| **a > 0).count() > 30);
                assert!(!masks.contains(&mask));
                for i in 0..w as usize {
                    assert_eq!(mask[i], 0);
                    assert_eq!(mask[mask.len() - 1 - i], 0);
                }
                masks.push(mask);
            }
        }
        assert_eq!(raster('?', [0; 4], 1.), Default::default());
        assert_eq!(raster('A', [0; 4], f32::NAN), Default::default());
    }
}
