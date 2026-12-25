//! Planning for one live DRM card. No modesets, protocol publication or
//! driver calls here. Only a successfully initialized head gets a position.
use crate::backend::api::OutputIdentity;
use crate::backend::wayland_udev::output_management::output_extent_is_supported;
use std::collections::VecDeque;

/// Keep working CRTCs fixed. When a connector has a single choice, an
/// earlier *new* connector may have to use an alternate encoder/CRTC.
/// Try free CRTCs first to preserve current encoder preferences.
pub(super) fn assign_crtcs<T: Eq + Copy>(
    fixed: &[Option<T>],
    candidates: &[Vec<T>],
) -> Vec<Option<T>> {
    fn assign<T: Eq + Copy>(
        head: usize,
        fixed: &[Option<T>],
        candidates: &[Vec<T>],
        assigned: &mut [Option<T>],
        seen: &mut [bool],
    ) -> bool {
        if fixed[head].is_some() || seen[head] {
            return false;
        }
        seen[head] = true;
        if let Some(&free) = candidates[head]
            .iter()
            .find(|&&c| !assigned.contains(&Some(c)))
        {
            assigned[head] = Some(free);
            return true;
        }
        for &crtc in &candidates[head] {
            if let Some(peer) = assigned.iter().position(|&c| c == Some(crtc))
                && assign(peer, fixed, candidates, assigned, seen)
            {
                assigned[head] = Some(crtc);
                return true;
            }
        }
        false
    }

    let mut assigned = fixed.to_vec();
    let mut seen = vec![false; fixed.len()];
    for head in 0..fixed.len() {
        seen.fill(false);
        assign(head, fixed, candidates, &mut assigned, &mut seen);
    }
    assigned
}

/// Start a new row only when extending the old one would exceed
/// the same framebuffer limit enforced on client layout changes.
#[derive(Default)]
pub(super) struct Packing {
    right: i32,
    top: i32,
    bottom: i32,
}

impl Packing {
    pub(super) fn push(&mut self, size: (i32, i32)) -> Option<(i32, i32)> {
        let mut origin = (self.right, self.top);
        if !output_extent_is_supported(origin, size) {
            origin = (0, self.bottom);
            if !output_extent_is_supported(origin, size) {
                return None;
            }
        }
        self.right = origin.0 + size.0;
        self.top = origin.1;
        self.bottom = self.bottom.max(origin.1 + size.1);
        Some(origin)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Head {
    identity: OutputIdentity,
    panel_mm: (i32, i32),
    size: (i32, i32),
    pub origin: (i32, i32),
    pub scale: f64,
}

impl Head {
    pub(super) fn from_output(out: &super::KmsOutputState) -> Self {
        let mm = out.output.physical_properties().size;
        Self {
            identity: out.identity.clone(),
            panel_mm: (mm.w, mm.h),
            size: out.mode_size,
            origin: out.origin,
            scale: out.output.current_scale().fractional_scale(),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.size == other.size
            && self.panel_mm == other.panel_mm
    }

    fn overlaps(&self, other: &Self) -> bool {
        let (x, y) = self.origin;
        let (u, v) = other.origin;
        x < u.saturating_add(other.size.0)
            && u < x.saturating_add(self.size.0)
            && y < v.saturating_add(other.size.1)
            && v < y.saturating_add(self.size.1)
    }
}

/// Per-master history is bounded and deliberately contains no output
/// objects, DRM handles, power state or color pipeline requests.
#[derive(Default)]
pub(super) struct Layouts(VecDeque<Vec<Head>>);

fn valid(heads: &[Head]) -> bool {
    heads.iter().enumerate().all(|(i, h)| {
        output_extent_is_supported(h.origin, h.size)
            && heads[..i]
                .iter()
                .all(|other| h.identity.connector != other.identity.connector && !h.overlaps(other))
    })
}

impl Layouts {
    pub(super) fn remember(&mut self, heads: Vec<Head>) {
        if heads.len() < 2 || !valid(&heads) {
            return;
        }
        self.0.retain(|old| {
            old.len() != heads.len() || !heads.iter().all(|h| old.iter().any(|o| h.matches(o)))
        });
        self.0.push_front(heads);
        self.0.truncate(8);
    }

    /// Restore an exact topology irrespective of DRM enumeration order.
    /// A more recent arrangement of surviving heads takes precedence.
    pub(super) fn place(&self, heads: &mut [Head], retained: &[bool]) -> bool {
        if heads.is_empty() {
            return true;
        }
        for saved in self.0.iter().filter(|s| s.len() == heads.len()) {
            let mut translation = None;
            let compatible = heads.iter().zip(retained).all(|(h, &live)| {
                let Some(old) = saved.iter().find(|o| h.matches(o)) else {
                    return false;
                };
                if !live {
                    return true;
                }
                let delta = (
                    i64::from(h.origin.0) - i64::from(old.origin.0),
                    i64::from(h.origin.1) - i64::from(old.origin.1),
                );
                *translation.get_or_insert(delta) == delta
            });
            if compatible {
                for (h, &live) in heads.iter_mut().zip(retained) {
                    let old = saved.iter().find(|o| h.matches(o)).unwrap();
                    h.origin = old.origin;
                    if !live {
                        h.scale = old.scale;
                    }
                }
                return true;
            }
        }
        // Keep vertical stacks and deliberate offsets. Rebase the survivors
        // together so a removed top/left head leaves no empty leading area.
        let mut min = (i32::MAX, i32::MAX);
        for (head, &live) in heads.iter().zip(retained) {
            if live {
                min.0 = min.0.min(head.origin.0);
                min.1 = min.1.min(head.origin.1);
            }
        }
        let mut right = 0;
        for (head, &live) in heads.iter_mut().zip(retained) {
            if live {
                head.origin.0 = head.origin.0.saturating_sub(min.0);
                head.origin.1 = head.origin.1.saturating_sub(min.1);
                right = right.max(head.origin.0.saturating_add(head.size.0));
            }
        }
        for (head, &live) in heads.iter_mut().zip(retained) {
            if !live {
                head.origin = (right, 0);
                right = right.saturating_add(head.size.0);
            }
        }
        if !valid(heads) {
            // An old overlapping layout or an excessively sparse arrangement
            // cannot safely be extended. Use the startup packing.
            let mut packing = Packing::default();
            for head in heads {
                // A retained non-preferred mode can be larger than the
                // freshly probed one. Never publish a partial repack.
                let Some(origin) = packing.push(head.size) else {
                    return false;
                };
                head.origin = origin;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(name: &str, x: i32, y: i32) -> Head {
        Head {
            identity: OutputIdentity::connector_only(name),
            panel_mm: (500, 300),
            size: (800, 600),
            origin: (x, y),
            scale: 1.0,
        }
    }

    #[test]
    fn wide_desktops_wrap_at_the_tallest_head_and_never_overflow() {
        let mut packing = Packing::default();
        assert_eq!(packing.push((16384, 2000)), Some((0, 0)));
        assert_eq!(packing.push((16384, 1000)), Some((16384, 0)));
        assert_eq!(packing.push((5000, 600)), Some((0, 2000)));
        assert_eq!(packing.push((i32::MAX, 1)), None);
        assert_eq!(packing.push((1, 32768)), None);
        assert_eq!(packing.push((1, 500)), Some((5000, 2000)));
    }

    #[test]
    fn constrained_outputs_can_displace_new_but_never_live_routes() {
        let routes = [vec![1, 2], vec![2, 3], vec![1]];
        assert_eq!(
            assign_crtcs(&[None; 3], &routes),
            [Some(2), Some(3), Some(1)]
        );
        assert_eq!(
            assign_crtcs(&[Some(1), None, None], &routes),
            [Some(1), Some(2), None]
        );
        assert_eq!(
            assign_crtcs(&[None, None, Some(1)], &routes),
            [Some(2), Some(3), Some(1)]
        );
        assert_eq!(
            assign_crtcs(&[None; 3], &[vec![1], vec![1], vec![2]]),
            [Some(1), None, Some(2)]
        );
    }

    #[test]
    fn reconnect_restores_positions_and_scale_without_replacing_live_preferences() {
        let mut saved = Layouts::default();
        let mut upper = head("DP-1", 0, 0);
        upper.scale = 1.5;
        saved.remember(vec![upper, head("DP-2", 100, 600)]);
        let mut live = [head("DP-2", 0, 0), head("DP-1", 800, 0)];
        live[0].scale = 1.25;
        saved.place(&mut live, &[true, false]);
        assert_eq!((live[0].origin, live[0].scale), ((100, 600), 1.25));
        assert_eq!((live[1].origin, live[1].scale), ((0, 0), 1.5));
    }

    #[test]
    fn incompatible_panel_size_or_mode_cannot_inherit_an_old_layout() {
        let mut saved = Layouts::default();
        saved.remember(vec![head("DP-1", 0, 0), head("DP-2", 0, 600)]);
        for change in 0..3 {
            let mut live = [head("DP-1", 0, 0), head("DP-2", 0, 0)];
            match change {
                0 => live[1].identity.monitor_serial = Some("replacement".into()),
                1 => live[1].size.0 += 1,
                _ => live[1].panel_mm.0 += 1,
            }
            saved.place(&mut live, &[true, false]);
            assert_eq!(live[1].origin, (800, 0));
        }
    }

    #[test]
    fn removing_a_left_head_preserves_vertical_offsets_and_newer_edits_win() {
        let mut saved = Layouts::default();
        let mut stack = [head("a", 800, 60), head("b", 850, 660)];
        saved.remember(vec![head("dock", 0, 0), stack[0].clone(), stack[1].clone()]);
        saved.place(&mut stack, &[true, true]);
        assert_eq!([stack[0].origin, stack[1].origin], [(0, 0), (50, 600)]);
        stack[1].origin = (800, 0);
        let mut new = [head("dock", 0, 0), stack[0].clone(), stack[1].clone()];
        saved.place(&mut new, &[false, true, true]);
        assert_eq!(
            [new[0].origin, new[1].origin, new[2].origin],
            [(1600, 0), (0, 0), (800, 0)]
        );
    }

    #[test]
    fn invalid_layouts_are_not_replayed_and_history_is_bounded() {
        let mut saved = Layouts::default();
        for x in [-10, 400, i32::MAX] {
            saved.remember(vec![head("a", 0, 0), head("b", x, 0)]);
        }
        assert!(saved.0.is_empty());
        for n in 0..20 {
            saved.remember(vec![head("a", 0, 0), head(&n.to_string(), 800, 0)]);
        }
        assert_eq!(saved.0.len(), 8);
    }
}
