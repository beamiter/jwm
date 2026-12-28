//! Layout planning across DRM cards. No modesets, protocol publication or
//! driver calls here. Only a successfully initialized head gets a position.
use crate::backend::api::OutputIdentity;
use crate::backend::wayland_udev::output_management::{
    desktop_pixel_size, output_extent_is_supported,
};
use smithay::utils::Transform;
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
    refresh_mhz: i32,
    pub origin: (i32, i32),
    pub scale: f64,
    pub transform: Transform,
}

impl Head {
    pub(super) fn from_output(out: &super::KmsOutputState) -> Self {
        let mm = out.output.physical_properties().size;
        Self {
            identity: out.identity.clone(),
            panel_mm: (mm.w, mm.h),
            size: out.mode_size,
            refresh_mhz: out.output.current_mode().map_or(0, |m| m.refresh),
            origin: out.origin,
            scale: out.output.current_scale().fractional_scale(),
            transform: out.output.current_transform(),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.size == other.size
            && self.panel_mm == other.panel_mm
    }

    // Preserve the exact connector dimensions in size for timing lookup.
    fn desktop_size(&self) -> (i32, i32) {
        desktop_pixel_size(self.size, self.transform)
    }

    fn overlaps(&self, other: &Self) -> bool {
        let (w, h) = self.desktop_size();
        let (ow, oh) = other.desktop_size();
        let (x, y) = self.origin;
        let (u, v) = other.origin;
        x < u.saturating_add(ow)
            && u < x.saturating_add(w)
            && y < v.saturating_add(oh)
            && v < y.saturating_add(h)
    }
}

/// Return a non-default mode only if the exact timing is still advertised.
/// Never approximate a remembered refresh using a nearby mode.
pub(super) fn returning_mode<T: Copy>(
    available: &[T],
    preferred: T,
    saved: (i32, i32, i32),
    timing: impl Fn(T) -> (i32, i32, i32),
) -> Option<T> {
    if timing(preferred) == saved || saved.2 <= 0 {
        return None;
    }
    available.iter().copied().find(|&m| timing(m) == saved)
}

/// Per-master history is bounded and deliberately contains no output
/// objects, DRM handles, power state or color pipeline requests.
#[derive(Default)]
pub(super) struct Layouts(VecDeque<Vec<Head>>);

fn valid(heads: &[Head]) -> bool {
    heads.iter().enumerate().all(|(i, h)| {
        output_extent_is_supported(h.origin, h.desktop_size())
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

    /// Look up the latest complete set of returning panels. The caller
    /// must still check the exact timings against the new connector modes.
    pub(super) fn returning_modes(
        &self,
        panels: &[(&OutputIdentity, (i32, i32))],
    ) -> Option<Vec<(i32, i32, i32)>> {
        self.0
            .iter()
            .filter(|set| set.len() == panels.len())
            .find_map(|set| {
                panels
                    .iter()
                    .map(|&(id, mm)| {
                        set.iter()
                            .find(|h| h.identity == *id && h.panel_mm == mm)
                            .map(|h| (h.size.0, h.size.1, h.refresh_mhz))
                    })
                    .collect()
            })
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
                // A surviving head may have been rotated while its peer
                // was absent. Do not restore a layout that no longer fits.
                if h.desktop_size() != old.desktop_size() {
                    return false;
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
                        h.transform = old.transform;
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
                right = right.max(head.origin.0.saturating_add(head.desktop_size().0));
            }
        }
        for (head, &live) in heads.iter_mut().zip(retained) {
            if !live {
                head.origin = (right, 0);
                right = right.saturating_add(head.desktop_size().0);
            }
        }
        if !valid(heads) {
            // An old overlapping layout or an excessively sparse arrangement
            // cannot safely be extended. Use the startup packing.
            let mut packing = Packing::default();
            for head in heads {
                // A retained non-preferred mode can be larger than the
                // freshly probed one. Never publish a partial repack.
                let Some(origin) = packing.push(head.desktop_size()) else {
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
            refresh_mhz: 60_000,
            origin: (x, y),
            scale: 1.0,
            transform: Transform::Normal,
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
    fn returning_portrait_head_preserves_the_connector_mode_and_live_rotation() {
        let mut saved = Layouts::default();
        let mut portrait = head("DP-1", 0, 0);
        portrait.transform = Transform::_90;
        let right = head("DP-2", 600, 0);
        saved.remember(vec![portrait.clone(), right.clone()]);
        let panels = [
            (&portrait.identity, portrait.panel_mm),
            (&right.identity, right.panel_mm),
        ];
        assert_eq!(
            saved.returning_modes(&panels).unwrap()[0],
            (800, 600, 60_000)
        );
        let mut heads = [head("DP-1", 800, 0), head("DP-2", 0, 0)];
        assert!(saved.place(&mut heads, &[false, true]));
        assert_eq!(heads[0].transform, Transform::_90);
        assert_eq!(heads[1].origin, (600, 0));
        assert!(valid(&heads));

        heads[0].transform = Transform::Normal;
        assert!(saved.place(&mut heads, &[true, false]));
        assert_eq!(heads[1].origin, (800, 0));
        assert!(valid(&heads));
    }

    #[test]
    fn a_missing_or_approximate_timing_keeps_the_preferred_mode() {
        let preferred = (1280, 720, 74_998);
        let saved = (1280, 768, 59_870);
        let available = [preferred, saved];
        let choose = |mode| returning_mode(&available, preferred, mode, |m| m);
        assert_eq!(choose(saved), Some(saved));
        assert_eq!(choose(preferred), None);
        assert_eq!(choose((1280, 768, 59_940)), None);
        assert_eq!(choose((1280, 720, 59_870)), None);
        assert_eq!(choose((1280, 768, 0)), None);
    }

    #[test]
    fn matching_panels_recover_the_latest_mixed_modes_in_connector_order() {
        let mut history = Layouts::default();
        let top = head("DP-1", 0, 0);
        let mut bottom = head("card1-DP-1", 0, 600);
        history.remember(vec![top.clone(), bottom.clone()]);
        bottom.size = (1280, 768);
        bottom.refresh_mhz = 59_870;
        history.remember(vec![top.clone(), bottom.clone()]);
        let primary = (&top.identity, top.panel_mm);
        let aux = (&bottom.identity, bottom.panel_mm);
        assert_eq!(
            history.returning_modes(&[aux, primary]),
            Some(vec![(1280, 768, 59_870), (800, 600, 60_000)])
        );
        assert_eq!(history.returning_modes(&[primary]), None);
        assert_eq!(
            history.returning_modes(&[primary, (&bottom.identity, (400, 300))]),
            None
        );
        bottom.identity.monitor_serial = Some("replacement".into());
        assert_eq!(
            history.returning_modes(&[primary, (&bottom.identity, bottom.panel_mm)]),
            None
        );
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
