//! Vertex ranges for the shared client edge shader. The first four vertices
//! preserve every existing filled-quad user. The next ten form a closed ring.

use super::window_animation::WindowAnimationFrame;

pub(crate) const QUAD: (i32, i32) = (0, 4);
pub(crate) const CLIENT_RING: (i32, i32) = (4, 10);

/// The shadow shader is nonzero inside a window. Skip work there only if
/// an actual later draw overwrites that area before a backdrop can sample it.
#[derive(Clone, Copy)]
pub(crate) struct ShadowCaster {
    pub opaque_buffer: bool,
    pub opacity: f32,
    pub animation: WindowAnimationFrame,
    pub transformed: bool,
    pub backdrop_sampled: bool,
    pub corner_radius: f32,
    pub shadow_radius: f32,
    pub spread: f32,
    pub offset: [f32; 2],
    pub bottom_extra: f32,
}

impl ShadowCaster {
    pub(crate) fn vertices(self) -> (i32, i32) {
        // The shader keeps 2 * spread + radius + 4 pixels at every edge.
        // Expansion consumes one spread. The offset and the heavier bottom
        // (one translation plus one stretch) must fit inside the other.
        if self.opaque_buffer
            && self.opacity == 1.0
            && self.animation == WindowAnimationFrame::REST
            && !self.transformed
            && !self.backdrop_sampled
            && self.corner_radius >= 0.0
            && self.shadow_radius.is_finite()
            && self.corner_radius <= self.shadow_radius
            && self.spread.is_finite()
            && self.spread > 0.0
            && self.offset[0].abs() <= self.spread
            && self.offset[1].abs() + 2.0 * self.bottom_extra.abs() <= self.spread
        {
            CLIENT_RING
        } else {
            QUAD
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_proven_opaque_interior_can_remove_shadow_fragments() {
        let eligible = ShadowCaster {
            opaque_buffer: true,
            opacity: 1.0,
            animation: WindowAnimationFrame::REST,
            transformed: false,
            backdrop_sampled: false,
            corner_radius: 10.0,
            shadow_radius: 10.0,
            spread: 24.0,
            offset: [-24.0, 4.0],
            bottom_extra: 10.0,
        };
        assert_eq!(eligible.vertices(), CLIENT_RING);
        let reject = |modify: fn(&mut ShadowCaster)| {
            let mut s = eligible;
            modify(&mut s);
            assert_eq!(s.vertices(), QUAD);
        };
        reject(|s| s.opaque_buffer = false);
        reject(|s| s.opacity = 0.999);
        reject(|s| s.opacity = f32::NAN);
        reject(|s| s.animation.dy = -1.0);
        reject(|s| s.animation.scale = 0.98);
        reject(|s| s.transformed = true);
        reject(|s| s.backdrop_sampled = true);
        reject(|s| s.corner_radius = 11.0);
        reject(|s| s.shadow_radius = f32::NAN);
        reject(|s| s.offset[0] -= 0.5);
        reject(|s| s.offset[1] = -4.5);
        reject(|s| s.bottom_extra += 0.1);
        reject(|s| s.spread = f32::INFINITY);
    }
}
