//! 窗口显示控制模块
//!
//! 这个模块负责管理窗口的显示和隐藏，包括动画效果

use crate::backend::api::Backend;
use crate::config::CONFIG;
use crate::core::animation::AnimationKind;
use crate::core::models::{ClientGeometry, ClientKey, MonitorKey};
use crate::core::types::Rect;
use crate::jwm::Jwm;
use log::warn;
use std::time::Instant;

/// Native animation ticks own the real window position; a repeated show must
/// not jump ahead to logical geometry and then back to the next visual sample.
fn shown_window_position(
    composited: bool,
    logical: (i32, i32),
    visual: Option<Rect>,
) -> (i32, i32) {
    if !composited && let Some(visual) = visual {
        (visual.x, visual.y)
    } else {
        logical
    }
}

pub(super) fn hidden_x_left_of_desktop(desktop_left: i32, total_width: i32) -> i32 {
    desktop_left.saturating_sub(total_width.max(1).saturating_mul(2))
}

fn is_fully_left_of_desktop(x: i32, total_width: i32, desktop_left: i32) -> bool {
    i64::from(x) + i64::from(total_width.max(1)) <= i64::from(desktop_left)
}

/// Park one geometry without borrowing the layout/fullscreen `old_*` slot.
/// Repeated hides preserve the first visible rectangle until a show consumes
/// it.
pub(super) fn stage_hidden_geometry(geometry: &mut ClientGeometry, restore: Rect, hidden_x: i32) {
    if geometry.hidden_restore_rect.is_none() {
        geometry.hidden_restore_rect = Some(restore);
    }
    geometry.x = hidden_x;
    geometry.hidden_x = Some(hidden_x);
}

/// Where a parked geometry goes back to, decided before anything is touched
/// so a caller can see whether it needs the legacy fallback at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HiddenRestore {
    /// The semantic slot `hide_client` filled.
    Slot(Rect),
    /// An older JWM left only `old_x`, and it is on-screen.
    OldX,
    /// An older JWM left `old_x` off-screen too; the caller supplies a
    /// visible x.
    LegacyFallback,
}

/// Plan the restore of a parked geometry, or `None` when it is not parked.
/// Pure and cheap: `show_client` runs it for every client on every arrange,
/// and only a [`HiddenRestore::LegacyFallback`] answer is worth computing a
/// work area for.
pub(super) fn plan_hidden_restore(
    geometry: &ClientGeometry,
    desktop_left: i32,
) -> Option<HiddenRestore> {
    let total_width = geometry
        .w
        .saturating_add(geometry.border_w.saturating_mul(2));
    let was_parked = geometry.hidden_x.is_some()
        || geometry.hidden_restore_rect.is_some()
        || is_fully_left_of_desktop(geometry.x, total_width, desktop_left);
    if !was_parked {
        return None;
    }
    Some(match geometry.hidden_restore_rect {
        Some(restore) => HiddenRestore::Slot(restore),
        None if is_fully_left_of_desktop(geometry.old_x, total_width, desktop_left) => {
            HiddenRestore::LegacyFallback
        }
        None => HiddenRestore::OldX,
    })
}

/// Consume a parked geometry. `legacy_fallback_x` is used only for a client
/// left by an older JWM whose overloaded `old_x` is itself off-screen.
pub(super) fn restore_hidden_geometry(
    geometry: &mut ClientGeometry,
    desktop_left: i32,
    legacy_fallback_x: i32,
) -> Option<Rect> {
    let plan = plan_hidden_restore(geometry, desktop_left)?;
    geometry.hidden_x = None;
    geometry.hidden_restore_rect = None;

    let restore = match plan {
        HiddenRestore::Slot(restore) => restore,
        HiddenRestore::OldX => Rect::new(geometry.old_x, geometry.y, geometry.w, geometry.h),
        HiddenRestore::LegacyFallback => {
            Rect::new(legacy_fallback_x, geometry.y, geometry.w, geometry.h)
        }
    };
    geometry.x = restore.x;
    geometry.y = restore.y;
    geometry.w = restore.w;
    geometry.h = restore.h;
    Some(restore)
}

impl Jwm {
    pub(super) fn desktop_left_edge(&self) -> i32 {
        self.state
            .monitors
            .values()
            .map(|monitor| monitor.geometry.m_x)
            .min()
            .unwrap_or(0)
    }

    /// 显示/隐藏指定显示器上的所有窗口
    ///
    /// 根据每个窗口在显示器上的可见性决定显示或隐藏
    pub(crate) fn showhide_monitor(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        if let Some(stack_clients) = self.state.monitor_stack.get(mon_key).cloned() {
            for client_key in stack_clients {
                self.showhide_client(backend, client_key, mon_key);
            }
        }
    }

    /// 根据窗口在指定显示器上的可见性，显示或隐藏窗口
    pub(crate) fn showhide_client(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        mon_key: MonitorKey,
    ) {
        // Desktop widgets follow their output, including areas outside the
        // work area. A floating-client resize would clamp them on every arrange.
        // Dock windows manage their own visibility via togglebar /
        // position_secondary_bar_on_monitor.  Letting show_client run on them
        // causes an infinite loop: move_window sends ConfigureWindow with the
        // hidden position, then resize_client's constrain_to_monitor clamps it
        // by 1 px, generating a ConfigureNotify that re-triggers arrange.
        if self
            .state
            .clients
            .get(client_key)
            .is_some_and(|c| c.state.is_dock || c.state.is_desktop)
        {
            return;
        }

        let is_visible = self.is_client_visible_on_monitor(client_key, mon_key);

        if is_visible {
            self.show_client(backend, client_key);
        } else {
            self.hide_client(backend, client_key);
        }
    }

    /// 显示窗口（将窗口移动到可见区域）
    ///
    /// - 取消任何进行中的隐藏动画
    /// - 恢复窗口的可见位置
    /// - 对浮动窗口应用正确的几何
    pub(crate) fn show_client(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        // Cancel any in-flight Hide animation so it doesn't keep moving
        // the window off-screen.  Preserve Layout / Appear animations so
        // that repeated arrange() calls don't kill in-flight transitions.
        self.animations.remove_if_hide(client_key);
        if self.scratchpads.get("term") == Some(&client_key) {
            backend.set_terminal_exit_visual(None);
        }

        // Prefer the semantic restore slot. The geometric fallback adopts
        // clients hidden by an older JWM that only left `old_x` plus an
        // off-screen coordinate. Comparing with the desktop's true left edge
        // keeps legitimate negative-origin windows from being mistaken for
        // hidden clients. The fallback needs the monitor's work area, which
        // walks every client on the monitor: computed only for the client
        // that will use it, or every arrange would be quadratic.
        let desktop_left = self.desktop_left_edge();
        let plan = self.state.clients.get(client_key).map(|client| {
            (
                client.mon,
                plan_hidden_restore(&client.geometry, desktop_left),
            )
        });
        let legacy_fallback_x = match plan {
            Some((monitor, Some(HiddenRestore::LegacyFallback))) => monitor
                .and_then(|monitor| self.monitor_work_area(monitor))
                .map_or(desktop_left, |area| area.x),
            _ => desktop_left,
        };
        let resized_restore = self.state.clients.get_mut(client_key).and_then(|client| {
            let geometry = &mut client.geometry;
            let size = (geometry.w, geometry.h);
            restore_hidden_geometry(geometry, desktop_left, legacy_fallback_x)
                .filter(|rect| (rect.w, rect.h) != size)
        });

        let (win, x, y, is_floating, is_fullscreen) =
            if let Some(client) = self.state.clients.get(client_key) {
                (
                    client.win,
                    client.geometry.x,
                    client.geometry.y,
                    client.state.is_floating,
                    client.state.is_fullscreen,
                )
            } else {
                warn!("[show_client] Client {:?} not found", client_key);
                return;
            };

        let composited = backend.has_compositor();
        let visual = (!composited)
            .then(|| {
                self.animations
                    .current_visual_rect(client_key, Instant::now())
            })
            .flatten();
        let (show_x, show_y) = shown_window_position(composited, (x, y), visual);
        // A parked client may now belong to a smaller output. Reveal the
        // new size and position together, even without a tiling pass.
        let result = if let Some(rect) = resized_restore {
            self.refit_keeping_restore_slot(backend, client_key, rect)
        } else {
            self.move_window(backend, win, show_x, show_y)
        };
        if let Err(e) = result {
            warn!("[show_client] Failed to restore window {:?}: {:?}", win, e);
        }

        if is_floating && !is_fullscreen {
            let (w, h) = if let Some(client) = self.state.clients.get(client_key) {
                (client.geometry.w, client.geometry.h)
            } else {
                return;
            };
            self.resize_client(backend, client_key, x, y, w, h, false);
        }
    }

    /// 隐藏窗口（将窗口移动到屏幕外）
    ///
    /// - 保存当前位置以便后续恢复
    /// - 将窗口移动到屏幕左侧外
    /// - 使用滑出动画（如果启用）
    pub(crate) fn hide_client(&mut self, backend: &mut dyn Backend, client_key: ClientKey) {
        let cfg = CONFIG.load();
        // Workspace transitions and modal-shell commits own (or suppress) the
        // whole view change, including outgoing windows. A leftover Hide would
        // keep the ordinary immediate compositor path waiting on a timer.
        // Live tiled resizing also suppresses layout interpolation. Do not
        // let that unrelated arrange cut short a named dropdown's own exit.
        let named_exit = self.scratchpads.values().any(|&key| key == client_key)
            && self
                .animations
                .active
                .get(&client_key)
                .is_some_and(|animation| animation.kind == AnimationKind::Hide);
        // A transfer to a background tag stages its destination before the
        // first hide. Sliding all the way to the desktop's left edge would
        // carry the outgoing window across unrelated monitors.
        let staged_transfer = self.state.clients.get(client_key).is_some_and(|client| {
            !client.state.is_hidden
                && client.geometry.hidden_x.is_none()
                && client.geometry.hidden_restore_rect.is_some()
        });
        let animation = (cfg.motion_enabled()
            && ((!self.suppress_layout_animation && !staged_transfer) || named_exit))
            .then(|| (cfg.animation_duration(), cfg.animation_easing()));
        self.hide_client_with_animation(backend, client_key, animation);
    }

    /// A native Hide moves the real input window on every tick. Keep the
    /// visual path off neighbouring outputs. The last tick still parks the
    /// window at its logical position to the left of the entire desktop.
    fn hide_slide_x(&self, key: ClientKey, visual: Rect, parked: Rect) -> Option<i32> {
        let client = &self.state.clients[key];
        let Some(owner) = client.mon.and_then(|m| self.state.monitors.get(m)) else {
            return Some(parked.x);
        };
        // A repeated arrange must never animate a parked window back across
        // the desktop. The active slide, if any, uses its sampled visual.
        if visual == parked || self.state.monitors.len() < 2 {
            return Some(parked.x);
        }
        let left = owner.geometry.m_x;
        let right = left.saturating_add(owner.geometry.m_w);
        let top = visual.y.min(parked.y);
        let bottom = (i64::from(visual.y) + i64::from(visual.h))
            .max(i64::from(parked.y) + i64::from(parked.h))
            + 2 * i64::from(client.geometry.border_w.max(0));
        let mut blocked_left = false;
        let mut blocked_right = false;
        for monitor in self.state.monitors.values() {
            let g = &monitor.geometry;
            if i64::from(g.m_y) >= bottom || g.m_y.saturating_add(g.m_h) <= top {
                continue;
            }
            blocked_left |= g.m_x < left;
            blocked_right |= g.m_x.saturating_add(g.m_w) > right;
        }
        if !blocked_left {
            Some(parked.x)
        } else if !blocked_right && visual.x >= left && visual.x < right {
            Some(right)
        } else {
            // An interior monitor has no safe horizontal exit.
            None
        }
    }

    fn hide_client_with_animation(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        animation: Option<(std::time::Duration, crate::core::animation::Easing)>,
    ) {
        let (win, x, y, w, h, width) = if let Some(client) = self.state.clients.get(client_key) {
            (
                client.win,
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
                client.total_width(),
            )
        } else {
            warn!("[hide_client] Client {:?} not found", client_key);
            return;
        };

        let hidden_x = hidden_x_left_of_desktop(self.desktop_left_edge(), width);

        // Save visible geometry in its own semantic slot so show_client can
        // restore it without overwriting `old_*` (the layout/fullscreen
        // previous rectangle), then update client.geometry to the hidden
        // position. This prevents
        // tick_animations from snapping the window back on-screen when the
        // Hide animation completes.
        //
        // The explicit restore slot survives repeated arrange calls and output
        // topology changes, so neither can overwrite the last visible geometry
        // with an obsolete off-screen coordinate.
        if let Some(client) = self.state.clients.get_mut(client_key) {
            let restore = Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            );
            stage_hidden_geometry(&mut client.geometry, restore, hidden_x);
            // y, w, h stay unchanged
        }

        let slide = animation.and_then(|(duration, easing)| {
            // A scratchpad toggle already planned its upward slide.
            let scratchpad_slide = self.scratchpads.values().any(|&key| key == client_key)
                && self
                    .animations
                    .active
                    .get(&client_key)
                    .is_some_and(|anim| anim.kind == AnimationKind::Hide);
            let visual = self
                .animations
                .current_visual_rect(client_key, Instant::now())
                .unwrap_or(Rect::new(x, y, w, h));
            let mut target = Rect::new(hidden_x, y, w, h);
            if !scratchpad_slide {
                target.x = self.hide_slide_x(client_key, visual, target)?;
            }
            Some((duration, easing, scratchpad_slide, visual, target))
        });
        if let Some((duration, easing, scratchpad_slide, visual, target)) = slide {
            if !scratchpad_slide {
                self.animations.start(
                    client_key,
                    visual,
                    target,
                    duration,
                    easing,
                    AnimationKind::Hide,
                );
            }
            // When compositor is active, move the actual X11 window to the
            // hidden position immediately.  The compositor handles the visual
            // slide-out via the scene, but the X server delivers input events
            // based on the real window geometry — without this the hidden
            // window still receives hover/click events at its old position.
            let nested_terminal = self.scratchpads.get("term") == Some(&client_key)
                && self.sync_terminal_exit_visual(backend) == Some(client_key);
            if backend.has_compositor() || nested_terminal {
                if let Err(e) = self.move_window(backend, win, hidden_x, y) {
                    warn!(
                        "[hide_client] Failed to move window off-screen {:?}: {:?}",
                        win, e
                    );
                }
            }
        } else {
            // A previous layout/appear animation must not move this hidden
            // client back on screen on the next non-composited render tick.
            self.animations.remove(client_key);
            if self.scratchpads.get("term") == Some(&client_key) {
                backend.set_terminal_exit_visual(None);
            }
            if let Err(e) = self.move_window(backend, win, hidden_x, y) {
                warn!("[hide_client] Failed to hide window {:?}: {:?}", win, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HiddenRestore, hidden_x_left_of_desktop, is_fully_left_of_desktop, plan_hidden_restore,
        restore_hidden_geometry, stage_hidden_geometry,
    };
    use crate::core::models::ClientGeometry;
    use crate::core::types::Rect;

    #[test]
    fn repeated_native_show_uses_visual_position_until_motion_finishes() {
        use crate::core::animation::{AnimationKind, AnimationManager, Easing};
        use std::time::{Duration, Instant};

        let key = slotmap::SlotMap::<crate::core::models::ClientKey, ()>::new().insert(());
        let mut animations = AnimationManager::new();
        let source = Rect::new(0, 0, 100, 100);
        let target = Rect::new(200, 100, 100, 100);
        let logical = (target.x, target.y);
        animations.start(
            key,
            source,
            target,
            Duration::from_secs(1),
            Easing::Linear,
            AnimationKind::Layout,
        );
        let halfway = animations.active[&key].started_at + Duration::from_millis(500);
        animations.remove_if_hide(key);
        let visual = animations.current_visual_rect(key, halfway);
        assert_eq!(
            super::shown_window_position(false, logical, visual),
            (100, 50)
        );
        assert_eq!(super::shown_window_position(true, logical, visual), logical);

        animations.start(
            key,
            source,
            target,
            Duration::from_secs(1),
            Easing::Linear,
            AnimationKind::Hide,
        );
        animations.remove_if_hide(key);
        let visual = animations.current_visual_rect(key, Instant::now());
        assert_eq!(
            super::shown_window_position(false, logical, visual),
            logical
        );
    }

    #[test]
    fn immediate_hide_cancels_old_motion() {
        use crate::backend::common_define::WindowId;
        use crate::core::animation::{AnimationKind, Easing};
        use crate::core::models::WMClient;
        use crate::jwm::Jwm;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use std::time::Duration;

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        for kind in [
            AnimationKind::Layout,
            AnimationKind::Appear,
            AnimationKind::Hide,
        ] {
            let mut client = WMClient::new(WindowId::from_raw(42));
            client.geometry.x = 100;
            client.geometry.y = 200;
            client.geometry.w = 300;
            client.geometry.h = 400;
            let key = jwm.state.clients.insert(client);
            jwm.animations.start(
                key,
                Rect::new(0, 0, 300, 400),
                Rect::new(100, 200, 300, 400),
                Duration::from_secs(1),
                Easing::Linear,
                kind,
            );
            jwm.hide_client_with_animation(&mut backend, key, None);
            assert!(!jwm.animations.active.contains_key(&key), "{kind:?}");
            let client = &jwm.state.clients[key];
            assert!(client.geometry.x < 0, "{kind:?}");
            assert_eq!(
                client.geometry.hidden_restore_rect,
                Some(Rect::new(100, 200, 300, 400))
            );
        }
    }

    #[test]
    fn suppressed_hide_cancels_old_motion_and_preserves_restore() {
        use crate::backend::common_define::WindowId;
        use crate::core::animation::{AnimationKind, Easing};
        use crate::core::models::WMClient;
        use crate::jwm::Jwm;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use std::time::Duration;

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        for kind in [
            AnimationKind::Layout,
            AnimationKind::Appear,
            AnimationKind::Hide,
        ] {
            let mut client = WMClient::new(WindowId::from_raw(42));
            client.geometry.x = 100;
            client.geometry.y = 200;
            client.geometry.w = 300;
            client.geometry.h = 400;
            let key = jwm.state.clients.insert(client);
            jwm.animations.start(
                key,
                Rect::new(0, 0, 300, 400),
                Rect::new(100, 200, 300, 400),
                Duration::from_secs(1),
                Easing::Linear,
                kind,
            );
            jwm.suppress_layout_animation = true;
            jwm.hide_client(&mut backend, key);
            assert!(!jwm.animations.active.contains_key(&key), "{kind:?}");
            let client = &jwm.state.clients[key];
            assert!(client.geometry.x < 0, "{kind:?}");
            assert_eq!(
                client.geometry.hidden_restore_rect,
                Some(Rect::new(100, 200, 300, 400))
            );
        }
    }

    #[test]
    fn ordinary_hide_still_animates_when_not_suppressed() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::Jwm;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut client = WMClient::new(WindowId::from_raw(43));
        client.geometry.x = 100;
        client.geometry.y = 200;
        client.geometry.w = 300;
        client.geometry.h = 400;
        let key = jwm.state.clients.insert(client);
        jwm.hide_client(&mut backend, key);
        assert_eq!(
            jwm.animations.active[&key].kind,
            crate::core::animation::AnimationKind::Hide
        );
    }

    #[test]
    fn hide_on_the_right_exits_right_but_parks_left_and_never_replays() {
        use crate::backend::common_define::WindowId;
        use crate::core::animation::Easing;
        use crate::core::models::WMClient;
        use crate::jwm::Jwm;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use std::time::Duration;

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, -1280, 0, 1280, 800),
            output(2, 0, 120, 800, 600),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut client = WMClient::new(WindowId::from_raw(44));
        client.mon = Some(jwm.state.monitor_order[1]);
        client.geometry.x = 20;
        client.geometry.y = 160;
        client.geometry.w = 300;
        client.geometry.h = 250;
        let key = jwm.state.clients.insert(client);
        let timing = Some((Duration::from_secs(30), Easing::Linear));
        jwm.hide_client_with_animation(&mut backend, key, timing);
        let started = jwm.animations.active[&key].started_at;
        assert_eq!(jwm.animations.active[&key].to.x, 800);
        let g = &jwm.state.clients[key].geometry;
        assert!(g.x + g.w < -1280);
        assert_eq!(g.hidden_x, Some(g.x));
        assert_eq!(g.hidden_restore_rect, Some(Rect::new(20, 160, 300, 250)));
        jwm.hide_client_with_animation(&mut backend, key, timing);
        assert_eq!(jwm.animations.active[&key].started_at, started);
        jwm.animations.remove(key);
        jwm.hide_client_with_animation(&mut backend, key, timing);
        assert!(!jwm.animations.active.contains_key(&key));
        jwm.show_client(&mut backend, key);
        assert_eq!(jwm.state.clients[key].geometry.x, 20);
        assert_eq!(jwm.state.clients[key].geometry.hidden_x, None);
    }

    #[test]
    fn hide_respects_vertical_offsets_borders_and_interior_outputs() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::Jwm;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, -800, 400, 800, 600),
            output(2, 0, 0, 800, 800),
            output(3, 800, 0, 800, 800),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut client = WMClient::new(WindowId::from_raw(45));
        client.mon = Some(jwm.state.monitor_order[1]);
        client.geometry.border_w = 2;
        let key = jwm.state.clients.insert(client);
        let plan = |y| {
            jwm.hide_slide_x(
                key,
                Rect::new(10, y, 200, 300),
                Rect::new(-1208, y, 200, 300),
            )
        };
        // The bottom border is flush with the top of the left monitor.
        assert_eq!(plan(96), Some(-1208));
        assert_eq!(plan(97), None);
    }

    #[test]
    fn visible_geometry_with_overflowing_right_edge_is_not_restored() {
        let mut geometry = ClientGeometry::default();
        geometry.x = i32::MAX - 10;
        geometry.w = 100;
        geometry.old_x = 20;
        let before = geometry.clone();
        assert_eq!(plan_hidden_restore(&geometry, i32::MAX), None);
        assert_eq!(restore_hidden_geometry(&mut geometry, i32::MAX, 30), None);
        assert_eq!(geometry, before);
    }

    #[test]
    fn hidden_position_stays_left_of_negative_origin_outputs() {
        let hidden_x = hidden_x_left_of_desktop(-1920, 800);
        assert_eq!(hidden_x, -3520);
        assert!(is_fully_left_of_desktop(hidden_x, 800, -1920));
        assert!(!is_fully_left_of_desktop(-1600, 800, -1920));
    }

    #[test]
    fn hidden_position_saturates_instead_of_overflowing() {
        let hidden_x = hidden_x_left_of_desktop(i32::MIN + 10, i32::MAX);
        assert_eq!(hidden_x, i32::MIN);
        assert!(is_fully_left_of_desktop(hidden_x, i32::MAX, 0));
    }

    #[test]
    fn fullscreen_hide_restore_never_overwrites_the_layout_return_rectangle() {
        let pre_fullscreen = Rect::new(240, 120, 960, 720);
        let fullscreen = Rect::new(0, 0, 1920, 1080);
        let mut geometry = ClientGeometry {
            x: fullscreen.x,
            y: fullscreen.y,
            w: fullscreen.w,
            h: fullscreen.h,
            old_x: pre_fullscreen.x,
            old_y: pre_fullscreen.y,
            old_w: pre_fullscreen.w,
            old_h: pre_fullscreen.h,
            ..Default::default()
        };

        stage_hidden_geometry(&mut geometry, fullscreen, -3840);
        // A repeated arrange/hide observes the parked coordinate but must keep
        // the first visible rectangle.
        let parked = Rect::new(geometry.x, geometry.y, geometry.w, geometry.h);
        stage_hidden_geometry(&mut geometry, parked, -3840);

        assert_eq!(geometry.hidden_restore_rect, Some(fullscreen));
        assert_eq!(
            Rect::new(
                geometry.old_x,
                geometry.old_y,
                geometry.old_w,
                geometry.old_h,
            ),
            pre_fullscreen
        );
        assert_eq!(
            restore_hidden_geometry(&mut geometry, 0, 0),
            Some(fullscreen)
        );
        assert_eq!(
            Rect::new(geometry.x, geometry.y, geometry.w, geometry.h),
            fullscreen
        );

        // This is the geometry assignment performed when fullscreen exits.
        geometry.x = geometry.old_x;
        geometry.y = geometry.old_y;
        geometry.w = geometry.old_w;
        geometry.h = geometry.old_h;
        assert_eq!(
            Rect::new(geometry.x, geometry.y, geometry.w, geometry.h),
            pre_fullscreen
        );
    }

    #[test]
    fn legacy_offscreen_client_uses_a_visible_fallback_without_a_restore_slot() {
        let mut geometry = ClientGeometry {
            x: -4000,
            y: 70,
            w: 800,
            h: 600,
            old_x: -4000,
            hidden_x: Some(-4000),
            ..Default::default()
        };

        assert_eq!(
            restore_hidden_geometry(&mut geometry, -1920, -1920),
            Some(Rect::new(-1920, 70, 800, 600))
        );
        assert!(geometry.hidden_x.is_none());
        assert!(geometry.hidden_restore_rect.is_none());
    }

    #[test]
    fn only_a_legacy_offscreen_client_needs_the_work_area_fallback() {
        // A window on screen is not parked: nothing to restore.
        let visible = ClientGeometry {
            x: 100,
            y: 70,
            w: 800,
            h: 600,
            ..Default::default()
        };
        assert_eq!(plan_hidden_restore(&visible, 0), None);

        // Parked by this JWM: the slot answers, whatever `old_x` says.
        let slot = Rect::new(240, 120, 960, 720);
        let mut parked = ClientGeometry {
            x: 100,
            y: 70,
            w: 800,
            h: 600,
            old_x: -4000,
            ..Default::default()
        };
        stage_hidden_geometry(&mut parked, slot, -3840);
        assert_eq!(
            plan_hidden_restore(&parked, 0),
            Some(HiddenRestore::Slot(slot))
        );

        // Left by an older JWM with `old_x` on screen.
        let legacy = ClientGeometry {
            x: -4000,
            y: 70,
            w: 800,
            h: 600,
            old_x: 120,
            hidden_x: Some(-4000),
            ..Default::default()
        };
        assert_eq!(plan_hidden_restore(&legacy, 0), Some(HiddenRestore::OldX));

        // Left by an older JWM with `old_x` off screen too: the one case
        // that costs a work-area computation.
        let legacy_offscreen = ClientGeometry {
            old_x: -4000,
            ..legacy
        };
        assert_eq!(
            plan_hidden_restore(&legacy_offscreen, 0),
            Some(HiddenRestore::LegacyFallback)
        );
        let mut restored = legacy_offscreen;
        assert_eq!(
            restore_hidden_geometry(&mut restored, 0, 0),
            Some(Rect::new(0, 70, 800, 600))
        );
    }
}
