//! A panel uses logical units internally; presentation supplies a per-output
//! framebuffer rectangle and scale. Input uses the inverse of the same map.
//! This module is a standalone geometry candidate until the Wayland renderer
//! and hit map both use it. Do not use it to rebase lock or topbar geometry.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PanelSpace {
    framebuffer: [f64; 4],
    scale: f64,
}

impl PanelSpace {
    pub(crate) fn new(framebuffer: [f64; 4], scale: f64) -> Option<Self> {
        let [x, y, w, h] = framebuffer;
        if !framebuffer.iter().all(|v| v.is_finite())
            || !scale.is_finite()
            || scale <= 0.0
            || w <= 0.0
            || h <= 0.0
            || !(x + w).is_finite()
            || !(y + h).is_finite()
            || !(w / scale).is_finite()
            || !(h / scale).is_finite()
            || x + w <= x
            || y + h <= y
        {
            return None;
        }
        Some(Self { framebuffer, scale })
    }

    pub(crate) fn for_viewport(rect: [f32; 4], scale: Option<f32>) -> Option<Self> {
        let scale = scale?;
        if !(scale > 1.0 && scale <= 4.0) {
            return None;
        }
        Self::new(rect.map(f64::from), f64::from(scale))
    }

    pub(crate) fn scale(self) -> f32 {
        self.scale as f32
    }

    pub(crate) fn local_rect(self) -> [f32; 4] {
        let [w, h] = self.logical_size();
        [0.0, 0.0, w as f32, h as f32]
    }

    pub(crate) fn rect_to_local(self, rect: [f32; 4]) -> [f32; 4] {
        let [x, y, w, h] = rect.map(f64::from);
        [
            ((x - self.framebuffer[0]) / self.scale) as f32,
            ((y - self.framebuffer[1]) / self.scale) as f32,
            (w / self.scale) as f32,
            (h / self.scale) as f32,
        ]
    }

    pub(crate) fn local_y(self, y: f64) -> f64 {
        (y - self.framebuffer[1]) / self.scale
    }

    pub(crate) fn projection(self, physical: &[f32; 16]) -> [f32; 16] {
        let [x, y, _, _] = self.framebuffer.map(|v| v as f32);
        let scale = self.scale();
        let mut scaled = *physical;
        for row in 0..4 {
            scaled[row] = physical[row] * scale;
            scaled[4 + row] = physical[4 + row] * scale;
            scaled[12 + row] = physical[12 + row] + physical[row] * x + physical[4 + row] * y;
        }
        scaled
    }

    pub(crate) fn logical_size(self) -> [f64; 2] {
        [
            self.framebuffer[2] / self.scale,
            self.framebuffer[3] / self.scale,
        ]
    }

    /// Exact, unrounded draw placement; hit targets use the inverse space.
    pub(crate) fn to_framebuffer(self, point: [f64; 2]) -> [f64; 2] {
        [
            self.framebuffer[0] + point[0] * self.scale,
            self.framebuffer[1] + point[1] * self.scale,
        ]
    }

    /// Half-open bounds preserve ownership at neighboring outputs. The
    /// returned offsets stay logical, including offsets into a text rail.
    pub(crate) fn hit_to_logical(self, point: [f64; 2]) -> Option<[f64; 2]> {
        let x = point[0] - self.framebuffer[0];
        let y = point[1] - self.framebuffer[1];
        if x >= 0.0 && y >= 0.0 && x < self.framebuffer[2] && y < self.framebuffer[3] {
            Some([x / self.scale, y / self.scale])
        } else {
            None
        }
    }

    /// Intersect a logical clip with the panel's output before converting it.
    /// The GL caller may round/scissor after applying its viewport transform.
    pub(crate) fn clip_to_framebuffer(self, rect: [f64; 4]) -> Option<[f64; 4]> {
        let [x, y, w, h] = rect;
        if !rect.iter().all(|v| v.is_finite())
            || w <= 0.0
            || h <= 0.0
            || !(x + w).is_finite()
            || !(y + h).is_finite()
        {
            return None;
        }
        let [width, height] = self.logical_size();
        let left = x.max(0.0);
        let top = y.max(0.0);
        let right = (x + w).min(width);
        let bottom = (y + h).min(height);
        if right <= left || bottom <= top {
            return None;
        }
        let [x, y] = self.to_framebuffer([left, top]);
        Some([
            x,
            y,
            (right - left) * self.scale,
            (bottom - top) * self.scale,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::PanelSpace;

    #[test]
    fn label_and_pointer_share_one_scale_with_no_early_rounding() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let panel = PanelSpace::new([1000.0, -700.0, 1024.0, 768.0], scale).unwrap();
            let text_offset = [137.375, 111.125];
            let actual = panel.to_framebuffer(text_offset);
            assert_eq!(panel.hit_to_logical(actual), Some(text_offset));
        }
    }

    #[test]
    fn two_x_reflows_in_512_by_384_and_draws_the_same_logical_rail_twice_as_large() {
        let native = PanelSpace::new([0.0, 0.0, 1024.0, 768.0], 2.0).unwrap();
        assert_eq!(native.logical_size(), [512.0, 384.0]);
        assert_eq!(
            native.clip_to_framebuffer([70.0, 133.5, 34.0, 17.0]),
            Some([140.0, 267.0, 68.0, 34.0])
        );
        assert_eq!(native.hit_to_logical([174.0, 284.0]), Some([87.0, 142.0]));
    }

    #[test]
    fn clips_and_rejects_points_across_a_negative_origin_output_seam() {
        let left = PanelSpace::new([-1024.0, -80.0, 1024.0, 768.0], 2.0).unwrap();
        let right = PanelSpace::new([0.0, -80.0, 1024.0, 768.0], 1.0).unwrap();
        assert_eq!(
            left.clip_to_framebuffer([508.0, 20.0, 12.0, 20.0]),
            Some([-8.0, -40.0, 8.0, 40.0])
        );
        assert_eq!(left.hit_to_logical([0.0, -40.0]), None);
        assert_eq!(right.hit_to_logical([0.0, -40.0]), Some([0.0, 40.0]));
        assert_eq!(left.clip_to_framebuffer([512.0, 0.0, 12.0, 12.0]), None);
    }

    #[test]
    fn invalid_geometry_or_scale_never_becomes_an_active_transform() {
        assert!(PanelSpace::new([0.0, 0.0, 0.0, 768.0], 2.0).is_none());
        assert!(PanelSpace::new([0.0, 0.0, 1024.0, 768.0], 0.0).is_none());
        assert!(PanelSpace::new([0.0, 0.0, 1024.0, 768.0], f64::NAN).is_none());
        let panel = PanelSpace::new([0.0, 0.0, 1024.0, 768.0], 1.0).unwrap();
        assert_eq!(panel.hit_to_logical([f64::INFINITY, 80.0]), None);
        assert_eq!(panel.clip_to_framebuffer([0.0, 0.0, -2.0, 15.0]), None);
    }
}
