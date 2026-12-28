//! Build a local, immutable layout. A network source ID may only select
//! an existing plan. Areas, pointer positions and cursor images use the
//! same units for the duration of a grant.
use super::super::{
    RemoteResult,
    x11_capture::{ActiveMonitor, CaptureArea},
    x11_input::InputArea,
};
use image::RgbImage;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    pub(super) fn monitor(m: &ActiveMonitor) -> Self {
        Self {
            x: m.origin.0.into(),
            y: m.origin.1.into(),
            w: m.size.0.into(),
            h: m.size.1.into(),
        }
    }

    pub(super) fn size(self) -> (u16, u16) {
        (self.w as u16, self.h as u16)
    }

    pub(super) fn input(self) -> InputArea {
        InputArea {
            origin: (self.x as i16, self.y as i16),
            size: Some(self.size()),
        }
    }

    fn overlap(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = (self.x + self.w).min(other.x + other.w) - x;
        let h = (self.y + self.h).min(other.y + other.h) - y;
        (w > 0 && h > 0).then_some(Self { x, y, w, h })
    }

    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }

    /// Copy only pixels actually covered by this output. Gaps between
    /// monitors stay black and cropped shares never expose adjacent pixels.
    fn paint(self, canvas: &mut [u8], monitor: Self, image: &RgbImage) {
        let Some(overlap) = self.overlap(monitor) else {
            return;
        };
        let src_width = monitor.w as usize * 3;
        let dst_width = self.w as usize * 3;
        let len = overlap.w as usize * 3;
        for y in overlap.y..overlap.y + overlap.h {
            let src = (y - monitor.y) as usize * src_width + (overlap.x - monitor.x) as usize * 3;
            let dst = (y - self.y) as usize * dst_width + (overlap.x - self.x) as usize * 3;
            canvas[dst..dst + len].copy_from_slice(&image.as_raw()[src..src + len]);
        }
    }
}

pub(super) struct Plan {
    pub area: CaptureArea,
    pub rect: Rect,
    pub monitors: Vec<usize>,
    pub disjoint: bool,
}

impl Plan {
    pub(super) fn local_cursor(
        &self,
        outputs: &[ActiveMonitor],
        point: (i32, i32),
    ) -> Option<(i32, i32)> {
        let local = |rect: Rect| {
            let x = point.0.checked_sub(rect.x)?;
            let y = point.1.checked_sub(rect.y)?;
            ((0..rect.w).contains(&x) && (0..rect.h).contains(&y)).then_some((x, y))
        };
        let p = local(self.rect)?;
        self.monitors
            .iter()
            .any(|&i| local(Rect::monitor(&outputs[i])).is_some())
            .then_some(p)
    }

    pub(super) fn paint(&self, canvas: &mut [u8], monitor: &ActiveMonitor, image: &RgbImage) {
        self.rect.paint(canvas, Rect::monitor(monitor), image);
    }

    pub(super) fn new(area: CaptureArea, outputs: &[ActiveMonitor]) -> RemoteResult<Self> {
        let root = outputs
            .iter()
            .map(Rect::monitor)
            .reduce(Rect::union)
            .ok_or("no active Wayland outputs")?;
        let mut selected = None;
        let rect = match &area {
            CaptureArea::Root => root,
            CaptureArea::Monitor(name) => {
                let index = outputs
                    .iter()
                    .position(|m| m.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("Wayland display {name} is not active"))?;
                selected = Some(index);
                Rect::monitor(&outputs[index])
            }
            CaptureArea::Region(r) => root
                .overlap(Rect {
                    x: r.x.into(),
                    y: r.y.into(),
                    w: r.width.into(),
                    h: r.height.into(),
                })
                .ok_or("Wayland sharing region is outside the desktop")?,
            CaptureArea::Window(_) => {
                return Err("use --wayland-select for individual application windows".into());
            }
        };
        super::super::frame::validate_dimensions(u16::try_from(rect.w)?, u16::try_from(rect.h)?)?;
        i16::try_from(rect.x + rect.w - 1)?;
        i16::try_from(rect.y + rect.h - 1)?;
        let monitors: Vec<_> = outputs
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                (selected.is_none_or(|index| index == i)
                    && rect.overlap(Rect::monitor(m)).is_some())
                .then_some(i)
            })
            .collect();
        if monitors.is_empty() {
            return Err("Wayland sharing region has no visible pixels".into());
        }
        // A later output wins on overlaps. Keep that paint order even
        // when the only updated output is underneath an unchanged one.
        let disjoint = monitors.iter().enumerate().all(|(i, &index)| {
            let rect = Rect::monitor(&outputs[index]);
            monitors[..i]
                .iter()
                .all(|&other| rect.overlap(Rect::monitor(&outputs[other])).is_none())
        });
        Ok(Self {
            rect,
            area,
            monitors,
            disjoint,
        })
    }
}

/// Keep the full scanout resolution and use the same units as each
/// output's signed origin. v8 only permits complete multi-head grants.
/// A region is an explicit logical rectangle. Never change its units,
/// even when the same grant can also switch to a full-size view.
pub(super) fn pixel_catalog(
    areas: &[CaptureArea],
    monitors: &[ActiveMonitor],
    sizes: &[(u16, u16)],
    selected_pixels: bool,
) -> Option<Vec<ActiveMonitor>> {
    if areas.is_empty()
        || monitors.len() != sizes.len()
        || (!selected_pixels && (monitors.len() < 2 || !areas.contains(&CaptureArea::Root)))
        || !areas
            .iter()
            .all(|a| matches!(a, CaptureArea::Root | CaptureArea::Monitor(_)))
        || monitors.iter().map(|m| m.size).eq(sizes.iter().copied())
    {
        return None;
    }
    let mut pixels = monitors.to_vec();
    for (m, &size) in pixels.iter_mut().zip(sizes) {
        m.size = size;
    }
    // Check the actual selection. An unrelated head outside the frame
    // limits cannot force the only shared monitor to downscale.
    for area in areas {
        Plan::new(area.clone(), &pixels).ok()?;
    }
    Some(pixels)
}

/// A click in a blank part of a combined image must not fall through to
/// an unshared output. Map the cursor to the nearest visible shared pixel.
pub(in crate::remote) fn project(
    monitors: &[ActiveMonitor],
    area: InputArea,
    x: i16,
    y: i16,
) -> Option<(i32, i32)> {
    let (w, h) = area.size?;
    let scope = Rect {
        x: area.origin.0.into(),
        y: area.origin.1.into(),
        w: w.into(),
        h: h.into(),
    };
    let (x, y) = (i32::from(x), i32::from(y));
    monitors
        .iter()
        .filter_map(|m| scope.overlap(Rect::monitor(m)))
        .map(|r| (x.clamp(r.x, r.x + r.w - 1), y.clamp(r.y, r.y + r.h - 1)))
        .min_by_key(|&(a, b)| i64::from(a - x).pow(2) + i64::from(b - y).pow(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::x11_capture::CaptureRegion;

    #[test]
    fn adjacent_mixed_scale_displays_use_pixels_only_for_a_complete_catalog() {
        let monitors = [
            ActiveMonitor {
                name: "A".into(),
                origin: (-64, 0),
                size: (51, 38),
                primary: true,
            },
            ActiveMonitor {
                name: "B".into(),
                origin: (0, 0),
                size: (48, 64),
                primary: false,
            },
        ];
        let sizes = [(64, 48), (48, 64)];
        let root = CaptureArea::Root;
        let selected = CaptureArea::Monitor("A".into());
        let areas = [selected.clone(), root.clone()];
        let pixels = pixel_catalog(&areas, &monitors, &sizes, false).unwrap();
        let plan = Plan::new(root.clone(), &pixels).unwrap();
        assert!(plan.disjoint);
        assert_eq!(plan.rect.size(), (112, 64));
        assert_eq!(plan.local_cursor(&pixels, (-1, 47)), Some((63, 47)));
        assert_eq!(plan.local_cursor(&pixels, (0, 48)), Some((64, 48)));
        assert_eq!(plan.local_cursor(&pixels, (-1, 48)), None);
        assert_eq!(project(&pixels, plan.rect.input(), -1, 47), Some((-1, 47)));
        assert_eq!(
            Plan::new(selected.clone(), &pixels).unwrap().rect.size(),
            (64, 48)
        );
        assert!(pixel_catalog(&[selected], &monitors, &sizes, false).is_none());
        let crop = CaptureArea::Region(CaptureRegion {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        for selected_pixels in [true, false] {
            assert!(
                pixel_catalog(
                    &[root.clone(), crop.clone()],
                    &monitors,
                    &sizes,
                    selected_pixels
                )
                .is_none()
            );
            assert!(pixel_catalog(&areas, &monitors, &[], selected_pixels).is_none());
            assert!(pixel_catalog(&areas, &monitors, &[(64, 48)], selected_pixels).is_none());
            assert!(
                pixel_catalog(&areas, &monitors, &[(51, 38), (48, 64)], selected_pixels).is_none()
            );
            assert!(
                pixel_catalog(
                    &areas,
                    &monitors,
                    &[(64, 48), (u16::MAX, 64)],
                    selected_pixels
                )
                .is_none()
            );
        }
    }

    #[test]
    fn native_resolution_needs_v9_for_one_display_and_preserves_monitor_scope() {
        let mut screen = ActiveMonitor {
            name: "A".into(),
            origin: (-1024, 0),
            size: (512, 384),
            primary: true,
        };
        let named = CaptureArea::Monitor(screen.name.clone());
        let monitor = std::slice::from_ref(&screen);
        for area in [CaptureArea::Root, named.clone()] {
            let selection = std::slice::from_ref(&area);
            assert!(pixel_catalog(selection, monitor, &[(1024, 768)], false).is_none());
            let pixels = pixel_catalog(selection, monitor, &[(1024, 768)], true).unwrap();
            let plan = Plan::new(area, &pixels).unwrap();
            assert_eq!(plan.rect.size(), (1024, 768));
            assert_eq!(plan.local_cursor(&pixels, (-1, 767)), Some((1023, 767)));
            assert_eq!(plan.local_cursor(&pixels, (0, 767)), None);
        }
        let a = screen.clone();
        screen.name = "B".into();
        screen.origin = (0, 0);
        let pixels = pixel_catalog(
            std::slice::from_ref(&named),
            &[a, screen],
            &[(1024, 768), (u16::MAX, 768)],
            true,
        )
        .unwrap();
        assert_eq!(Plan::new(named, &pixels).unwrap().monitors, [0]);
    }

    #[test]
    fn overlapping_outputs_must_be_painted_in_catalog_order() {
        let monitor = |name: &str, x| ActiveMonitor {
            name: name.into(),
            origin: (x, 0),
            size: (3, 1),
            primary: false,
        };
        let outputs = [monitor("A", -1), monitor("B", 1)];
        let plan = Plan::new(CaptureArea::Root, &outputs).unwrap();
        assert!(!plan.disjoint);
        let mut pixels = vec![0; 5 * 3];
        for v in [1, 3] {
            for (output, value) in outputs.iter().zip([v, 2]) {
                plan.paint(
                    &mut pixels,
                    output,
                    &RgbImage::from_pixel(3, 1, image::Rgb([value; 3])),
                );
            }
            assert!(pixels.chunks_exact(3).map(|p| p[0]).eq([v, v, 2, 2, 2]));
        }
        assert!(
            Plan::new(CaptureArea::Monitor("A".into()), &outputs)
                .unwrap()
                .disjoint
        );
    }

    #[test]
    fn logical_origin_crop_gaps_and_source_isolation() {
        let monitor = |name: &str, origin| ActiveMonitor {
            name: name.to_owned(),
            origin,
            size: (3, 2),
            primary: false,
        };
        let outputs = [monitor("Left", (-3, 1)), monitor("Right", (1, 0))];
        let plan = Plan::new(CaptureArea::Root, &outputs).unwrap();
        assert_eq!(plan.rect.size(), (7, 3));
        assert_eq!(plan.rect.input().origin, (-3, 0));
        let mut pixels = vec![0; 3 * 7 * 3];
        for (i, m) in outputs.iter().enumerate() {
            let image = RgbImage::from_pixel(3, 2, image::Rgb([1 + i as u8; 3]));
            plan.paint(&mut pixels, m, &image);
        }
        let rows = pixels.chunks_exact(3).map(|p| p[0]).collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                0, 0, 0, 0, 2, 2, 2, 1, 1, 1, 0, 2, 2, 2, 1, 1, 1, 0, 0, 0, 0
            ]
        );
        assert_eq!(project(&outputs, plan.rect.input(), 0, 2), Some((-1, 2)));
        let right = Plan::new(CaptureArea::Monitor("right".into()), &outputs).unwrap();
        assert_eq!(right.monitors, [1]);
        assert_eq!(project(&outputs, right.rect.input(), -3, 1), Some((1, 1)));
        let region = |x, width| {
            CaptureArea::Region(CaptureRegion {
                x,
                y: 0,
                width,
                height: 4,
            })
        };
        assert!(Plan::new(region(0, 1), &outputs).is_err());
        let crop = Plan::new(region(2, 9), &outputs).unwrap();
        assert_eq!(crop.rect.size(), (2, 3));
        assert_eq!(crop.monitors, [1]);
        let mut pixels = vec![0; 2 * 3 * 3];
        let right = RgbImage::from_fn(3, 2, |x, y| image::Rgb([(y * 3 + x + 1) as u8; 3]));
        crop.paint(&mut pixels, &outputs[1], &right);
        let rows = pixels.chunks_exact(3).map(|p| p[0]).collect::<Vec<_>>();
        assert_eq!(rows, [2, 3, 5, 6, 0, 0]);
    }
}
