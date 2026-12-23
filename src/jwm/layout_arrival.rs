//! A monitor transfer enters inside its destination instead of traversing
//! unrelated outputs. The input window is already at its final rectangle.
use super::Jwm;
use crate::backend::api::Backend;
use crate::config::CONFIG;
use crate::core::{
    animation::{AnimationKind, Easing},
    models::{ClientKey, MonitorKey},
    types::Rect,
};

fn arrival_rect(target: Rect, output: Rect, source: Rect) -> Option<Rect> {
    if target.w <= 0 || target.h <= 0 || output.w <= 0 || output.h <= 0 {
        return None;
    }
    let right = i64::from(output.x) + i64::from(output.w);
    let bottom = i64::from(output.y) + i64::from(output.h);
    if target.x < output.x
        || target.y < output.y
        || i64::from(target.x) + i64::from(target.w) > right
        || i64::from(target.y) + i64::from(target.h) > bottom
    {
        return None;
    }
    let inset_x = (target.w / 40).clamp(0, 18);
    let inset_y = (target.h / 40).clamp(0, 18);
    let w = (target.w - 2 * inset_x).max(1);
    let h = (target.h - 2 * inset_y).max(1);
    let dx = (i64::from(source.x) * 2 + i64::from(source.w))
        - (i64::from(output.x) * 2 + i64::from(output.w));
    let dy = (i64::from(source.y) * 2 + i64::from(source.h))
        - (i64::from(output.y) * 2 + i64::from(output.h));
    let (sx, sy) = if dx.abs() >= dy.abs() {
        (dx.signum() * 18, 0)
    } else {
        (0, dy.signum() * 18)
    };
    Some(Rect::new(
        (i64::from(target.x) + i64::from(inset_x) + sx)
            .clamp(i64::from(output.x), right - i64::from(w)) as i32,
        (i64::from(target.y) + i64::from(inset_y) + sy)
            .clamp(i64::from(output.y), bottom - i64::from(h)) as i32,
        w,
        h,
    ))
}

// Elastic can travel beyond either endpoint. A cross-output entry must
// stay inside its destination, including when that edge borders a lock shade.
fn arrival_easing(configured: Easing) -> Easing {
    match configured {
        Easing::Elastic => Easing::Spring,
        other => other,
    }
}

impl Jwm {
    pub(super) fn animate_layout_arrival(
        &mut self,
        backend: &mut dyn Backend,
        key: ClientKey,
        source: MonitorKey,
        destination: MonitorKey,
        preserve_drag: bool,
    ) {
        if source == destination {
            return;
        }
        let Some(client) = self.state.clients.get(key) else {
            return;
        };
        let win = client.win;
        // All transferred windows retire source-output spring positions,
        // including clients whose destination is not currently visible.
        backend.compositor_reset_window_reflow(win);
        if backend.has_compositor()
            && self
                .animations
                .active
                .get(&key)
                .is_some_and(|a| a.kind == AnimationKind::Layout)
        {
            // Even an ineligible or partially clipped transfer cannot retain
            // a source-output path produced by its intermediate arrange.
            self.animations.remove(key);
        }
        let cfg = CONFIG.load();
        let eligible = backend.has_compositor()
            && cfg.motion_enabled()
            && !preserve_drag
            && !self.monitor_key_is_locked(source)
            && !self.monitor_key_is_locked(destination)
            && self
                .state
                .monitors
                .get(destination)
                .is_some_and(|m| m.lt.is_tile())
            && client.mon == Some(destination)
            && self.is_client_visible_on_monitor(key, destination)
            && !client.state.is_hidden
            && !client.state.is_floating
            && !client.state.is_pip
            && !client.state.is_fullscreen
            && !client.state.is_maximize_realized()
            && !client.state.is_dock
            && !client.state.is_desktop
            && !client.state.is_swallowed
            && !client.is_status_bar(cfg.status_bar_name());
        if !eligible {
            return;
        }
        let Some((output, _)) = self.monitor_migration_areas(destination) else {
            return;
        };
        let Some((origin, _)) = self.monitor_migration_areas(source) else {
            return;
        };
        let g = &client.geometry;
        let target = Rect::new(g.x, g.y, g.w, g.h);
        let Some(start) = arrival_rect(target, output, origin) else {
            return;
        };
        // Do not replace an appearance, dismissal or floating trajectory.
        if self.animations.active.contains_key(&key) {
            return;
        }
        self.animations.start(
            key,
            start,
            target,
            cfg.animation_duration(),
            arrival_easing(cfg.layout_easing()),
            AnimationKind::Layout,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configured_entry_curves_keep_every_sample_in_destination() {
        let output = Rect::new(0, 0, 1280, 800);
        let target = Rect::new(0, 0, 700, 600);
        let from = arrival_rect(target, output, Rect::new(1280, 0, 1920, 1080)).unwrap();
        for easing in [
            Easing::Spring,
            Easing::Linear,
            Easing::EaseOut,
            Easing::EaseIn,
            Easing::EaseInOut,
            Easing::Bounce,
            Easing::Elastic,
        ] {
            let actual = arrival_easing(easing);
            if easing != Easing::Elastic {
                assert_eq!(actual, easing);
            }
            for sample in 0..=1000 {
                let t = actual.apply(sample as f32 / 1000.);
                assert!((0.0..=1.0).contains(&t), "{actual:?}: {t}");
                let x = from.x as f32 + (target.x - from.x) as f32 * t;
                let w = from.w as f32 + (target.w - from.w) as f32 * t;
                assert!(x >= 0. && x + w <= 1280.);
            }
        }
    }

    #[test]
    fn entry_stays_in_destination_even_across_a_third_output() {
        let dest = Rect::new(1920, 100, 1280, 900);
        let target = Rect::new(1920, 100, 700, 800);
        let source = Rect::new(-1920, 0, 1920, 1080);
        let start = arrival_rect(target, dest, source).unwrap();
        assert!(start.x >= dest.x && start.y >= dest.y);
        assert!(start.x + start.w <= dest.x + dest.w && start.y + start.h <= dest.y + dest.h);
        assert!(start.w < target.w && start.h < target.h);
        assert!(start.x <= target.x + 18);
    }
    #[test]
    fn arrival_replaces_an_arranged_layout_without_moving_input_geometry() {
        use crate::backend::common_define::WindowId;
        use crate::core::{animation::Easing, models::WMClient};
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use std::time::Duration;
        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1280, 900),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let source = jwm.state.monitor_order[0];
        let dest = jwm.state.monitor_order[1];
        let mut client = WMClient::new(WindowId::from_raw(0x8a21));
        client.mon = Some(dest);
        client.state.tags = 1;
        client.geometry.x = 2000;
        client.geometry.y = 100;
        client.geometry.w = 600;
        client.geometry.h = 500;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, dest);
        let target = Rect::new(2000, 100, 600, 500);
        let cfg = CONFIG.load();
        jwm.animations.start(
            key,
            Rect::new(0, 0, 600, 500),
            target,
            cfg.animation_duration(),
            cfg.layout_easing(),
            AnimationKind::Layout,
        );
        jwm.animate_layout_arrival(&mut backend, key, source, dest, false);
        let animation = &jwm.animations.active[&key];
        assert!(animation.from.x >= 1920);
        assert_eq!(animation.to, target);
        assert_eq!(jwm.state.clients[key].geometry.x, 2000);
        jwm.animations.remove(key);
        jwm.animations.start(
            key,
            Rect::new(2000, -500, 600, 500),
            target,
            Duration::from_secs(1),
            Easing::Linear,
            AnimationKind::Appear,
        );
        let old = jwm.animations.active[&key].from;
        jwm.animate_layout_arrival(&mut backend, key, source, dest, false);
        assert_eq!(jwm.animations.active[&key].kind, AnimationKind::Appear);
        assert_eq!(jwm.animations.active[&key].from, old);
    }

    #[test]
    fn invalid_or_foreign_targets_do_not_create_a_cross_output_path() {
        let output = Rect::new(-1280, 0, 1280, 800);
        assert!(arrival_rect(Rect::new(100, 100, 400, 300), output, output).is_none());
        assert!(arrival_rect(Rect::new(-1200, 10, 0, 300), output, output).is_none());
        let target = Rect::new(-1200, 10, 400, 300);
        let start = arrival_rect(target, output, Rect::new(0, 0, 1920, 1080)).unwrap();
        assert!(start.x > target.x && start.x + start.w <= 0);
    }
}
