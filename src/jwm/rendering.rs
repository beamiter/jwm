use crate::backend::api::Backend;
use crate::backend::common_define::{Pixel, SchemeType, WindowId};
use crate::backend::error::BackendError;
use crate::config::CONFIG;
use crate::core::animation::AnimationKind;
use crate::core::models::ClientKey;
use crate::core::types::Rect;
use log::info;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::Jwm;

type SceneEntry = (u64, i32, i32, u32, u32);

/// Per-WM capacity, never a memoized scene. Each presentation rebuilds
/// geometry, visibility, lock state and stacking from live clients.
#[derive(Default)]
pub(crate) struct RenderBuffers {
    frame: Frame,
    completed: Vec<ClientKey>,
    overrides: HashMap<ClientKey, Rect>,
    tabs: TabDelivery,
}

#[derive(Default)]
struct Frame {
    scene: Vec<SceneEntry>,
    system_windows: Vec<SceneEntry>,
    secondary_bar_wins: HashSet<WindowId>,
    closing_scratchpads: HashSet<ClientKey>,
}

#[derive(Default)]
struct TabDelivery {
    groups: Vec<crate::backend::compositor_common::window_tabs::TabGroup>,
    members: Vec<ClientKey>,
}

fn compositor_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();

    *ENABLED.get_or_init(|| {
        std::env::var("JWM_DEBUG_COMPOSITOR")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

fn push_scene_window(
    jwm: &Jwm,
    scene: &mut Vec<SceneEntry>,
    secondary_bar_wins: &HashSet<WindowId>,
    visual_overrides: &HashMap<ClientKey, Rect>,
    win_id: WindowId,
) {
    if secondary_bar_wins.contains(&win_id) {
        return;
    }

    let Some(&client_key) = jwm.state.win_to_client.get(&win_id) else {
        return;
    };
    let Some(client) = jwm.state.clients.get(client_key) else {
        return;
    };

    let (x, y, w, h) = if let Some(rect) = visual_overrides.get(&client_key) {
        (rect.x, rect.y, rect.w as u32, rect.h as u32)
    } else {
        (
            client.geometry.x,
            client.geometry.y,
            client.geometry.w as u32,
            client.geometry.h as u32,
        )
    };

    if w > 0 && h > 0 {
        scene.push((win_id.raw(), x, y, w, h));
    }
}

impl Jwm {
    pub(crate) fn battery_next_wakeup(&self, now: Instant) -> Duration {
        self.last_battery_poll.map_or(Duration::ZERO, |last| {
            crate::jwm::features::power::POLL_INTERVAL
                .saturating_sub(now.saturating_duration_since(last))
        })
    }

    /// Apply the X11 presentation contract for one compositor mode.
    ///
    /// Native mode needs server-side borders and, for animations, the sampled
    /// visual rectangle as the real window geometry. Composited mode keeps X
    /// borders at zero and places animated input windows at their logical
    /// target while the renderer interpolates the pixels independently.
    fn sync_x11_client_presentation(
        &self,
        backend: &mut dyn Backend,
        composited: bool,
        now: Instant,
    ) -> Result<(), BackendError> {
        if !backend.capabilities().supports_client_list {
            return Ok(());
        }

        let focused = self.get_selected_client_key();
        let attention_enabled = CONFIG.load().behavior().attention_animation;
        let entries: Vec<_> = self
            .state
            .clients
            .iter()
            .map(|(client_key, client)| {
                let border = if composited {
                    0
                } else {
                    client.geometry.border_w.max(0) as u32
                };
                let scheme = super::window_state::client_decoration_scheme(
                    focused == Some(client_key),
                    client.state.is_urgent,
                    client.state.is_pip,
                    attention_enabled,
                );
                // Hidden/Iconic clients have already crossed the checked
                // parking barrier. Never let a retained visual animation move
                // their real X window back out of that safe native slot.
                let animation_rect = (!client.state.is_hidden)
                    .then(|| self.animations.active.get(&client_key))
                    .flatten()
                    .map(|animation| {
                        if composited {
                            Rect::new(
                                client.geometry.x,
                                client.geometry.y,
                                client.geometry.w,
                                client.geometry.h,
                            )
                        } else {
                            animation.sample(now).0
                        }
                    });
                (client.win, border, scheme, animation_rect)
            })
            .collect();

        let mut failures = Vec::new();
        let mut pixels: HashMap<SchemeType, Option<Pixel>> = HashMap::new();
        for &(_, _, scheme, _) in &entries {
            if let std::collections::hash_map::Entry::Vacant(entry) = pixels.entry(scheme) {
                match backend.color_allocator().get_border_pixel_of(scheme) {
                    Ok(pixel) => {
                        entry.insert(Some(pixel));
                    }
                    Err(error) => {
                        failures.push(format!("allocate {scheme:?} border: {error}"));
                        entry.insert(None);
                    }
                }
            }
        }

        for (window, border, scheme, animation_rect) in entries {
            if let Some(pixel) = pixels.get(&scheme).copied().flatten()
                && let Err(error) = backend
                    .window_ops()
                    .set_decoration_style(window, border, pixel)
            {
                failures.push(format!("decorate {window:?}: {error}"));
            }
            if let Some(rect) = animation_rect {
                if let Err(error) = backend.window_ops().configure(
                    window,
                    rect.x,
                    rect.y,
                    rect.w.max(1) as u32,
                    rect.h.max(1) as u32,
                    border,
                ) {
                    failures.push(format!("configure {window:?}: {error}"));
                }
            }
        }
        if let Err(error) = backend.window_ops().flush() {
            failures.push(format!("flush X11 presentation: {error}"));
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(BackendError::Message(format!(
                "X11 presentation reconciliation had {} failure(s): {}",
                failures.len(),
                failures.join("; ")
            )))
        }
    }

    fn replay_compositor_runtime_state(&mut self, backend: &mut dyn Backend, now: Instant) {
        backend.compositor_apply_config();
        self.refresh_compositor_monitors(backend);
        // A compositor behind this replay may be a new one that has never
        // heard of the lock shades. Re-push them before anything else is
        // drawn: a locked monitor that came back uncovered is the one
        // failure this feature must not have.
        self.sync_monitor_shades(backend);
        // The compositor behind this replay may be freshly created with empty
        // groups, so push unconditionally and keep the delivery cache truthful
        // for the change-gated syncs that follow.
        self.deliver_window_groups(backend, true);

        let window_states: Vec<_> = self
            .state
            .clients
            .values()
            .map(|client| (client.win, client.state.is_urgent, client.state.is_pip))
            .collect();
        for (window, urgent, pip) in window_states {
            backend.compositor_set_window_urgent(window, urgent);
            backend.compositor_set_window_pip(window, pip);
        }

        backend.compositor_set_debug_hud(self.debug_hud_on);
        backend.compositor_set_debug_hud_extended(self.debug_hud_on);
        backend.compositor_set_magnifier(self.features.magnifier.enabled);
        backend.compositor_set_peek_mode(self.features.peek_active);

        let behavior = CONFIG.load().behavior().clone();
        let temperature = match self.night_light_override {
            Some(true) => behavior.night_light_temp,
            Some(false) => 0.0,
            None if behavior.night_light => Self::compute_night_light_temp(
                &behavior.night_light_start,
                &behavior.night_light_end,
                behavior.night_light_temp,
                behavior.night_light_transition_mins,
            ),
            None => 0.0,
        };
        backend.compositor_set_color_temperature(temperature);
        self.last_night_light_update = Some(now);
        self.reapply_idle_dim(backend);
        backend.compositor_force_full_redraw();
    }

    /// Change compositor mode while keeping native X11 presentation and
    /// JWM-owned renderer state coherent across the hand-off.
    pub(crate) fn set_compositor_enabled_reconciled(
        &mut self,
        backend: &mut dyn Backend,
        enabled: bool,
    ) -> Result<bool, BackendError> {
        let before = backend.has_compositor();
        if before == enabled {
            return Ok(false);
        }
        let now = Instant::now();
        let attempt_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok());
        self.features
            .compositor_transition
            .begin(enabled, attempt_unix_ms);

        // Stage native borders/animation geometry behind the overlay, then
        // flush before XComposite exposes the real window tree.
        if !enabled {
            if let Err(error) = self.sync_x11_client_presentation(backend, false, now) {
                if let Err(rollback) = self.sync_x11_client_presentation(backend, true, now) {
                    log::warn!(
                        "could not restore composited client presentation after failed staging: {rollback}"
                    );
                }
                self.features.compositor_transition.fail(error.to_string());
                return Err(error);
            }
        }

        let transition = backend.set_compositor_enabled(enabled);
        let after = backend.has_compositor();
        match transition {
            Err(error) => {
                // A backend error can theoretically arrive after its mode bit
                // changed (for example a trailing flush failure). Keep the
                // observed presentation coherent even though the caller still
                // receives the error.
                if after == enabled {
                    if enabled {
                        if let Err(sync_error) =
                            self.sync_x11_client_presentation(backend, true, now)
                        {
                            log::warn!(
                                "could not fully switch clients to composited presentation after a partial enable: {sync_error}"
                            );
                        }
                        self.replay_compositor_runtime_state(backend, now);
                    }
                } else if !enabled
                    && let Err(rollback) = self.sync_x11_client_presentation(backend, true, now)
                {
                    log::warn!(
                        "could not restore composited client presentation after failed disable: {rollback}"
                    );
                }
                self.features.compositor_transition.fail(error.to_string());
                return Err(error);
            }
            Ok(_) if after != enabled => {
                if !enabled
                    && let Err(rollback) = self.sync_x11_client_presentation(backend, true, now)
                {
                    log::warn!(
                        "could not restore composited client presentation after refused disable: {rollback}"
                    );
                }
                let error = BackendError::Message(format!(
                    "backend reported compositor transition without reaching {} state",
                    if enabled { "enabled" } else { "disabled" }
                ));
                self.features.compositor_transition.fail(error.to_string());
                return Err(error);
            }
            Ok(_) => {}
        }

        if enabled {
            if let Err(error) = self.sync_x11_client_presentation(backend, true, now) {
                // A disappearing client must not tear the newly created
                // compositor back down; its lifecycle event will retire it.
                // The renderer is nevertheless only partially reconciled, so
                // do not publish this hand-off as a success or acknowledge it
                // to the caller. Replay the remaining runtime state first so
                // the compositor that is now active is as coherent as possible.
                let transition_error = BackendError::Message(format!(
                    "compositor is enabled, but X11 presentation reconciliation failed: {error}"
                ));
                log::warn!("{transition_error}");
                self.replay_compositor_runtime_state(backend, now);
                self.features
                    .compositor_transition
                    .fail(transition_error.to_string());
                return Err(transition_error);
            }
            self.replay_compositor_runtime_state(backend, now);
        }
        self.features.compositor_transition.succeed();
        if enabled {
            self.cancel_native_root_wallpaper_work();
        } else {
            self.refresh_native_presentation(backend);
            self.features.native_root_key.clear();
            self.ensure_native_root_wallpaper(backend);
        }
        Ok(after != before)
    }

    /// Hand the compositor the current tab groups when they changed since the
    /// last delivery. Returns true when new groups were pushed.
    ///
    /// The push must not wait on the compositor's `needs_render` flag: that
    /// flag can only learn about a groups change through this very delivery,
    /// and damage-driven frames (`tick_animations`) consume it without ever
    /// delivering. A changed group set is therefore itself a reason to render
    /// — the compositor answers the push with `needs_render = true`, and the
    /// caller renders on the same pass.
    pub(super) fn sync_window_groups(&mut self, backend: &mut dyn Backend) -> bool {
        self.deliver_window_groups(backend, false)
    }

    fn deliver_window_groups(&mut self, backend: &mut dyn Backend, force: bool) -> bool {
        let mut tabs = std::mem::take(&mut self.render_buffers.tabs);
        let changed = self.refresh_window_groups(&mut tabs.groups, &mut tabs.members);
        if changed || force {
            backend.compositor_set_window_groups(tabs.groups.clone());
        }
        self.render_buffers.tabs = tabs;
        changed
    }

    fn sync_terminal_slide_clip(&self, backend: &mut dyn Backend) {
        let clip = (self.state.monitors.len() > 1)
            .then(|| {
                let key = *self.scratchpads.get("term")?;
                let animation = self.animations.active.get(&key)?;
                if !matches!(animation.kind, AnimationKind::Appear | AnimationKind::Hide) {
                    return None;
                }
                let client = self.state.clients.get(key)?;
                let output = &self.state.monitors.get(client.mon?)?.geometry;
                Some((
                    client.win,
                    Rect::new(output.m_x, output.m_y, output.m_w, output.m_h),
                ))
            })
            .flatten();
        backend.compositor_set_terminal_slide_clip(clip);
    }

    pub(super) fn render_pending_frame(&mut self, backend: &mut dyn Backend) {
        if !backend.has_compositor() {
            return;
        }
        // Skip if animations are active — tick_animations handles rendering
        // during animation frames, so we don't want to double-render.
        if self.animations.has_active() {
            return;
        }
        // Deliver tab groups before consulting the render gate, and let a
        // groups change open it: otherwise window add/remove frames rendered
        // from tick_animations leave the compositor painting a stale strip
        // until some unrelated event arms `needs_render` again.
        self.sync_terminal_slide_clip(backend);
        let groups_changed = self.sync_window_groups(backend);
        // When overview is active the prism rotation runs inside the render
        // pass (tick_overview_prism), but clear_needs_render() after
        // render_frame() wipes the flag it sets.  So we must keep rendering
        // every frame unconditionally while overview is up; vsync provides
        // natural ~60 fps pacing.
        if !groups_changed && !backend.compositor_needs_render() && !self.features.overview.active {
            return;
        }
        let _ = self.render_scene(backend, &HashMap::new());
    }

    /// Synchronize the one nested-only drawable copy without moving input.
    pub(super) fn sync_terminal_exit_visual(&self, backend: &mut dyn Backend) -> Option<ClientKey> {
        let candidate = self.scratchpads.get("term").copied().and_then(|key| {
            let client = self.state.clients.get(key)?;
            let animation = self.animations.active.get(&key)?;
            if !CONFIG.load().motion_enabled()
                || client.state.tags != 0
                || client.state.is_hidden
                || client.state.is_swallowed
                || animation.kind != AnimationKind::Hide
            {
                return None;
            }
            let rect = animation.sample(Instant::now()).0;
            let border = client.geometry.border_w.max(0);
            Some((
                key,
                client.win,
                crate::backend::api::Geometry {
                    x: rect.x.saturating_add(border),
                    y: rect.y.saturating_add(border),
                    w: rect.w.max(1) as u32,
                    h: rect.h.max(1) as u32,
                    border: border as u32,
                },
            ))
        });
        let accepted = backend.set_terminal_exit_visual(candidate.map(|(_, win, geo)| (win, geo)));
        accepted.then(|| candidate.map(|(key, _, _)| key)).flatten()
    }

    /// Submit the first dismissal visual in the same action that releases input.
    /// The ordinary immediate path skips active animations; waiting for the next
    /// full update can otherwise leave the previous (occluded) scene presented.
    pub(super) fn present_terminal_dismissal(&mut self, backend: &mut dyn Backend, key: ClientKey) {
        if self.scratchpads.get("term") != Some(&key)
            || !self
                .animations
                .active
                .get(&key)
                .is_some_and(|a| a.kind == AnimationKind::Hide)
        {
            return;
        }
        if !backend.has_compositor() {
            if self.sync_terminal_exit_visual(backend) == Some(key) {
                match backend.present_terminal_exit_visual() {
                    Ok(()) => log::info!("nested terminal dismissal first frame submitted"),
                    Err(error) => {
                        log::warn!("nested terminal dismissal first frame failed: {error:?}");
                    }
                }
            }
            return;
        }
        let now = Instant::now();
        let mut overrides = std::mem::take(&mut self.render_buffers.overrides);
        overrides.clear();
        overrides.extend(
            self.animations
                .active
                .iter()
                .map(|(&key, animation)| (key, animation.sample(now).0)),
        );
        self.sync_terminal_slide_clip(backend);
        self.sync_window_groups(backend);
        for key in overrides.keys() {
            if let Some(client) = self.state.clients.get(*key) {
                backend.compositor_reset_window_reflow(client.win);
            }
        }
        // Keep the timer-owned trajectory and cleanup intact; do not run the
        // hardware/background polling performed by tick_animations here.
        let result = self.render_scene(backend, &overrides);
        self.render_buffers.overrides = overrides;
        match result {
            Ok(rendered) => log::info!("terminal dismissal first frame: rendered={rendered}"),
            Err(error) => log::warn!("terminal dismissal first frame failed: {error:?}"),
        }
    }

    pub(super) fn tick_animations(&mut self, backend: &mut dyn Backend) {
        let now = Instant::now();
        // --- Night Light: update color temperature once per minute ---
        if backend.has_compositor() {
            let should_update = match self.last_night_light_update {
                Some(last) => now.saturating_duration_since(last) >= Duration::from_secs(60),
                None => true,
            };
            if should_update {
                self.last_night_light_update = Some(now);
                let cfg = CONFIG.load();
                let behavior = cfg.behavior();
                // A user override outranks the schedule until it is toggled
                // back, so the control-center row does not lose to the clock.
                let temp = match self.night_light_override {
                    Some(true) => behavior.night_light_temp,
                    Some(false) => 0.0,
                    None if behavior.night_light => Self::compute_night_light_temp(
                        &behavior.night_light_start,
                        &behavior.night_light_end,
                        behavior.night_light_temp,
                        behavior.night_light_transition_mins,
                    ),
                    None => 0.0,
                };
                backend.compositor_set_color_temperature(temp);
            }
        }

        // --- Battery: re-read on its own, slower interval. This is hardware
        // state rather than compositor state, so headless/non-composited
        // sessions consume the same deadline instead of leaving it at ZERO.
        if self.battery_next_wakeup(now).is_zero() {
            self.last_battery_poll = Some(now);
            self.poll_battery(backend);
            // Periodic re-read; skip while one is in flight so a hung nmcli
            // cannot pile up worker threads. "In flight" is the shared
            // predicate, not the bare handle: a job the OS refused a thread
            // for never publishes and never clears its slot, and keying on
            // the handle alone would leave this poll — and with it every
            // passive connectivity refresh — shut for the rest of the
            // session.
            if backend.has_compositor() {
                self.ensure_connectivity_refresh();
            }
        }
        // Adopt whatever background connectivity read has finished, whether
        // the periodic one above or one kicked off by a toggle.
        self.poll_connectivity_job();

        // The lock screen's PAM authentication runs on a worker so a slow
        // module cannot freeze the compositor; adopt its outcome here.
        self.poll_lock_auth_job(backend);

        // --- CPU / memory / network: a much faster interval, gated inside
        // the sampler because a rate divides by the gap actually observed.
        self.poll_resources();

        // The microphone recorder finishes its file off the event thread
        // after a key stop, and can die on its own (a USB microphone pulled
        // mid-recording); report either here so the MIC chip and the toast
        // never wait for the next keypress.
        self.poll_audio_recording(backend);

        // Clipboard capture runs on its own thread and connection; adopt what
        // it copied here.
        for payload in backend.drain_clipboard() {
            match payload {
                crate::backend::clipboard_offer::CapturedClipboard::Text(text) => {
                    self.record_clipboard(&text);
                }
                crate::backend::clipboard_offer::CapturedClipboard::Png(bytes) => {
                    self.record_clipboard_png(&bytes);
                }
            }
        }

        // Application discovery traverses desktop-entry trees and every PATH
        // directory on a worker. Publish a completed immutable snapshot here;
        // an open launcher keeps its query and is redrawn by the single flush
        // at the end of this tick.
        self.poll_launcher_catalog_job();
        self.poll_media_library_jobs();
        self.poll_media_launch_job(backend);

        // The wallpaper picker lists its directory on a worker; fill an open
        // picker in the same way.
        if self.poll_wallpaper_listing_job() {
            self.refresh_wallpaper_images(backend);
        }

        // The Shell Hub's slow controls are sampled off-thread. Always adopt
        // a completed value so a panel closed mid-read still warms the next
        // opening; only a visible Hub schedules periodic SWR refreshes.
        self.poll_control_snapshot_job();
        if self.features.system_ui.is_control_center() {
            self.ensure_control_snapshot_refresh(Instant::now());
        }

        // The Wi-Fi picker's scan and connect run on worker threads; adopt
        // their results here rather than blocking a frame on nmcli.
        self.poll_wifi_jobs(backend);
        self.poll_bluetooth_jobs(backend);

        // Wallpaper colour extraction decodes an image; the same applies.
        self.poll_wallpaper_theme(backend);
        self.poll_native_root_wallpaper(backend);
        self.ensure_native_root_wallpaper(backend);

        // Screenshot captures publish off-thread; push the completion toast
        // for any watcher whose PNG landed (or whose wait timed out).
        self.poll_screenshot_completion_jobs(backend);

        // Dim, lock, or blank a session nobody is at.
        self.poll_idle(backend);

        // Everything above may have rebuilt an open panel. Push it once,
        // after the last of them, so one tick costs at most one redraw.
        self.flush_system_ui(backend);

        let composited = backend.has_compositor();
        if composited {
            self.sync_terminal_slide_clip(backend);
        }
        // A live reduced-motion change retires the nested copy and its driver.
        if !CONFIG.load().motion_enabled()
            && backend.set_terminal_exit_visual(None)
            && let Some(&key) = self.scratchpads.get("term")
            && self
                .animations
                .active
                .get(&key)
                .is_some_and(|a| a.kind == AnimationKind::Hide)
        {
            self.animations.remove(key);
        }
        let nested_terminal = self.sync_terminal_exit_visual(backend);

        if !self.animations.has_active() {
            // Deliver tab groups ahead of the render gate, as
            // `render_pending_frame` does, and let a groups change open it.
            // This tick is the only delivery point on Wayland (the udev loop
            // never calls `render_compositor_immediate`), and a change that
            // dirties nothing in the compositor — a title-only
            // xdg_toplevel change, say — would otherwise sit unpainted in
            // the strip until unrelated damage arrived.
            let groups_changed = composited && self.sync_window_groups(backend);
            if composited && (groups_changed || backend.compositor_needs_render()) {
                // No animations but compositor has dirty windows (damage, add/remove, resize)
                let _ = self.render_scene(backend, &HashMap::new());
            }
            return;
        }

        let now = Instant::now();
        let active_animation_count = self.animations.active.len();
        let mut completed = std::mem::take(&mut self.render_buffers.completed);
        completed.reserve(active_animation_count);
        let mut visual_overrides = std::mem::take(&mut self.render_buffers.overrides);
        visual_overrides.clear();
        if composited {
            visual_overrides.reserve(active_animation_count);
        }

        // Entries are only removed after the render pass. Borrow them directly
        // instead of allocating a key snapshot and hashing every key again on
        // every animated frame.
        for (&key, anim) in &self.animations.active {
            let (rect, done) = anim.sample(now);

            let Some(client) = self.state.clients.get(key) else {
                completed.push(key);
                continue;
            };

            if composited {
                // This includes the last sample. The next static scene then
                // starts from the exact endpoint, with no spring tail.
                backend.compositor_reset_window_reflow(client.win);
                // Store visual override — compositor draws at interpolated position.
                // Real window is already at the target position (set by resizeclient).
                visual_overrides.insert(key, rect);
            } else if nested_terminal != Some(key) {
                // Non-composited fallback: physically move the window each frame
                if let Some(client) = self.state.clients.get(key) {
                    let _ = backend.window_ops().configure_animation_frame(
                        client.win,
                        crate::backend::api::Geometry {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w as u32,
                            h: rect.h as u32,
                            border: client.geometry.border_w as u32,
                        },
                    );
                }
            }

            if done {
                completed.push(key);
            }
        }

        if composited {
            // A layout animation can itself change the tab groups (window
            // opened/closed under an animated arrange); deliver before the
            // frame so the strip tracks the layout being animated.
            self.sync_window_groups(backend);
            let _ = self.render_scene(backend, &visual_overrides);
        }
        self.render_buffers.overrides = visual_overrides;

        let terminal_completed = nested_terminal.is_some_and(|key| completed.contains(&key));
        for key in completed.drain(..) {
            let trace_window = self.state.clients.get(key).map(|client| client.win);
            self.trace_terminal_focus("animation-completing", trace_window, 0);
            if let Some(animation) = self.animations.active.remove(&key)
                && !composited
                && animation.kind == AnimationKind::Hide
                && let Some(client) = self.state.clients.get(key)
            {
                // The visual endpoint of a dropdown is above its output;
                // native input must finish at the logical parking location.
                let _ = backend.window_ops().configure(
                    client.win,
                    client.geometry.x,
                    client.geometry.y,
                    client.geometry.w.max(1) as u32,
                    client.geometry.h.max(1) as u32,
                    client.geometry.border_w.max(0) as u32,
                );
            }
            self.trace_terminal_focus("animation-completed", trace_window, 0);
        }
        self.render_buffers.completed = completed;
        if terminal_completed {
            backend.set_terminal_exit_visual(None);
        }
    }

    fn render_scene(
        &mut self,
        backend: &mut dyn Backend,
        visual_overrides: &HashMap<ClientKey, Rect>,
    ) -> Result<bool, BackendError> {
        let mut frame = std::mem::take(&mut self.render_buffers.frame);
        self.build_compositor_scene_into(backend, visual_overrides, &mut frame);
        let focused = self
            .get_selected_client_key()
            .and_then(|ck| self.state.clients.get(ck))
            .map(|c| c.win.raw());
        // An empty stack is valid, e.g. a wallpaper-only desktop. Always
        // submit it so the last client can disappear from the framebuffer.
        let result = backend.compositor_render_frame(&frame.scene, focused);
        self.render_buffers.frame = frame;
        result
    }

    #[cfg(test)]
    pub(super) fn build_compositor_scene(
        &self,
        backend: &dyn Backend,
        visual_overrides: &HashMap<ClientKey, Rect>,
    ) -> Vec<SceneEntry> {
        let mut frame = Frame::default();
        self.build_compositor_scene_into(backend, visual_overrides, &mut frame);
        frame.scene
    }

    /// Build an ordered scene for the compositor: Vec<(window_id_raw, x, y, w, h)>
    /// from bottom to top, using the last_stacking order. For windows with
    /// active animation overrides, use the interpolated rect instead of actual geometry.
    fn build_compositor_scene_into(
        &self,
        backend: &dyn Backend,
        visual_overrides: &HashMap<ClientKey, Rect>,
        frame: &mut Frame,
    ) {
        let Frame {
            scene,
            system_windows,
            secondary_bar_wins,
            closing_scratchpads,
        } = frame;
        scene.clear();
        system_windows.clear();
        secondary_bar_wins.clear();
        closing_scratchpads.clear();
        let estimated_window_count = self.state.client_order.len()
            + self.secondary_bars.len()
            + self.override_redirect_windows.len();
        scene.reserve(estimated_window_count);
        let debug_compositor = compositor_debug_enabled();

        // Secondary bars are appended explicitly after managed windows. Build this
        // lookup once per frame rather than once for every monitor.
        secondary_bar_wins.extend(self.secondary_bars.values().filter_map(|bar_instance| {
            let bar_key = bar_instance.client_key?;
            Some(self.state.clients.get(bar_key)?.win)
        }));

        // Parked scratchpads leave the interactive stack immediately, but
        // their upward slides remain in the visual stack until completion.
        closing_scratchpads.extend(self.scratchpads.values().copied().filter(|key| {
            self.state.clients.get(*key).is_some_and(|client| {
                client.state.tags == 0 && !client.state.is_hidden && !client.state.is_swallowed
            }) && visual_overrides.contains_key(key)
                && self
                    .animations
                    .active
                    .get(key)
                    .is_some_and(|animation| animation.kind == AnimationKind::Hide)
        }));

        // Iterate all monitors, using last_stacking order (bottom to top)
        for &mon_key in &self.state.monitor_order {
            if debug_compositor {
                let has_stacking = self.last_stacking.get(mon_key).is_some();
                let stack_len = self
                    .last_stacking
                    .get(mon_key)
                    .map(|s| s.len())
                    .unwrap_or(0);
                let client_count = self
                    .state
                    .monitor_clients
                    .get(mon_key)
                    .map(|c| c.len())
                    .unwrap_or(0);
                info!(
                    "[compositor_scene] mon={:?} has_stacking={} stack_len={} clients={}",
                    mon_key, has_stacking, stack_len, client_count
                );
            }

            // Use last_stacking if available, otherwise fall back to
            // monitor_stack so the compositor still has something to render
            // when restack() hasn't run yet for this monitor. Iterate borrowed
            // storage directly to avoid cloning/collecting a temporary Vec every frame.
            if !closing_scratchpads.is_empty() {
                // Start with the normal layer policy. The dismissing terminal
                // visual alone is promoted above apps after scene substitution.
                for win_id in
                    self.monitor_stacking_order(mon_key, |key| closing_scratchpads.contains(&key))
                {
                    push_scene_window(self, scene, secondary_bar_wins, visual_overrides, win_id);
                }
            } else if let Some(stacking) = self.last_stacking.get(mon_key) {
                for &win_id in stacking {
                    push_scene_window(self, scene, secondary_bar_wins, visual_overrides, win_id);
                }
            } else if let Some(stack) = self.state.monitor_stack.get(mon_key) {
                // monitor_stack is top-to-bottom, so traverse it in reverse.
                for &client_key in stack.iter().rev() {
                    let Some(client) = self.state.clients.get(client_key) else {
                        continue;
                    };
                    if !self.is_client_visible_on_monitor(client_key, mon_key) {
                        continue;
                    }
                    push_scene_window(
                        self,
                        scene,
                        secondary_bar_wins,
                        visual_overrides,
                        client.win,
                    );
                }
            }
        }

        // Also include the status bar if present — but skip it when a large
        // override-redirect window (e.g. screenshot overlay) covers the bar area.
        // RGBA OR overlays don't participate in occlusion culling, so without
        // this check the real status bar would render beneath the overlay's
        // semi-transparent region, producing a "double bar" artifact.
        let overlay_win = backend.compositor_overlay_window();
        // Include per-monitor secondary status bars
        for bar_instance in self.secondary_bars.values() {
            if let Some(bar_key) = bar_instance.client_key {
                if let Some(bar) = self.state.clients.get(bar_key) {
                    let w = bar.geometry.w as u32;
                    let h = bar.geometry.h as u32;
                    if w > 0 && h > 0 {
                        scene.push((bar.win.raw(), bar.geometry.x, bar.geometry.y, w, h));
                    }
                }
            }
        }

        // Include override-redirect windows (menus, launchers, tooltips) on top.
        // These are not managed by the WM but must be composited.
        // Filter out the compositor's overlay window to avoid feedback loops.
        // Use cached geometries to avoid synchronous GetGeometry round-trips
        // on every frame (which add per-window X11 latency).
        for &or_win in &self.override_redirect_windows {
            if Some(or_win) == overlay_win {
                continue;
            }
            if let Some(&(x, y, w, h)) = self.or_window_geometries.get(&or_win) {
                if w > 0 && h > 0 {
                    scene.push((or_win.raw(), x, y, w, h));
                }
            }
        }

        self.apply_touchpad_preview_scene(scene);
        // Dismissal releases the real input stack immediately. Keep only the
        // terminal's in-flight visual above applications, including a new focus,
        // after workspace-preview substitution too. Security/system UI remains
        // above this application-only layer; no native window is raised.
        if let Some(&key) = self.scratchpads.get("term")
            && closing_scratchpads.contains(&key)
            && !self.features.system_ui.is_locked()
            && !backend.compositor_session_locked()
            && !self.client_is_on_locked_monitor(key)
            && let Some(client) = self.state.clients.get(key)
            && let Some(rect) = visual_overrides.get(&key)
        {
            scene.retain(|entry| entry.0 != client.win.raw());
            let config = CONFIG.load();
            let status_bar_name = config.status_bar_name();
            scene.retain(|entry| {
                let window = WindowId::from_raw(entry.0);
                let protected = self.override_redirect_windows.contains(&window)
                    || secondary_bar_wins.contains(&window)
                    || self
                        .state
                        .win_to_client
                        .get(&window)
                        .and_then(|key| self.state.clients.get(*key))
                        .is_some_and(|client| {
                            client.state.is_dock || client.is_status_bar(status_bar_name)
                        });
                if protected {
                    system_windows.push(*entry);
                }
                !protected
            });
            scene.push((
                client.win.raw(),
                rect.x,
                rect.y,
                rect.w.max(1) as u32,
                rect.h.max(1) as u32,
            ));
            scene.append(system_windows);
        }
    }

    /// A physical layout animation configures its first frame immediately.
    /// Reading that frame as the dropped rectangle would overwrite the WM's
    /// destination and make the next move start from the old drag position.
    pub(super) fn dropped_geometry(
        &self,
        backend: &dyn Backend,
        key: ClientKey,
        win: WindowId,
    ) -> Result<crate::backend::api::Geometry, BackendError> {
        if !backend.has_compositor()
            && let Some(animation) = self.animations.active.get(&key)
            && animation.kind == AnimationKind::Layout
            && let Some(client) = self.state.clients.get(key)
            && client.win == win
        {
            let g = &client.geometry;
            if animation.to == Rect::new(g.x, g.y, g.w, g.h) {
                return Ok(crate::backend::api::Geometry {
                    x: g.x,
                    y: g.y,
                    w: g.w as u32,
                    h: g.h as u32,
                    border: g.border_w as u32,
                });
            }
        }
        backend.window_ops().get_geometry(win)
    }

    pub(super) fn sync_focused_floating_geometry(&mut self, backend: &mut dyn Backend) {
        let sel_key = match self.get_selected_client_key() {
            Some(k) => k,
            None => return,
        };
        let win = match self.state.clients.get(sel_key) {
            // Maximize owns a realized client's live rect, and its floating_*
            // is the restore slot: a server rect read back here must not
            // overwrite either.
            Some(c) if c.state.is_maximize_realized() => return,
            Some(c) if c.state.is_floating => c.win,
            _ => return,
        };
        let geom = match self.dropped_geometry(backend, sel_key, win) {
            Ok(g) => g,
            Err(_) => return,
        };
        let changed = if let Some(client) = self.state.clients.get_mut(sel_key) {
            let nx = geom.x as i32;
            let ny = geom.y as i32;
            let nw = geom.w as i32;
            let nh = geom.h as i32;
            let changed = client.geometry.x != nx
                || client.geometry.y != ny
                || client.geometry.w != nw
                || client.geometry.h != nh;
            client.geometry.x = nx;
            client.geometry.y = ny;
            client.geometry.w = nw;
            client.geometry.h = nh;
            // PiP owns floating_* as the pre-PiP return rectangle.
            if !client.state.is_pip {
                client.geometry.floating_x = nx;
                client.geometry.floating_y = ny;
                client.geometry.floating_w = nw;
                client.geometry.floating_h = nh;
            }
            changed
        } else {
            false
        };
        if changed {
            self.broadcast_window_state_ipc(backend, sel_key);
        }
    }

    pub(super) fn configure_client(
        &self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(client) = self.state.clients.get(client_key) {
            // Compositor renders borders via GPU — tell X11 border is 0.
            let x11_bw = if backend.has_compositor() {
                0
            } else {
                client.geometry.border_w as u32
            };

            let server_x = if self.restart_client_off_view(backend, client_key) {
                super::visibility::hidden_x_left_of_desktop(
                    self.desktop_left_edge(),
                    client.total_width().max(1),
                )
            } else {
                client.geometry.x
            };
            backend.window_ops().configure(
                client.win,
                server_x,
                client.geometry.y,
                client.geometry.w as u32,
                client.geometry.h as u32,
                x11_bw,
            )?;

            // 分离装饰设置
            let scheme = super::window_state::client_decoration_scheme(
                self.get_selected_client_key() == Some(client_key),
                client.state.is_urgent,
                client.state.is_pip,
                CONFIG.load().behavior().attention_animation,
            );
            let border_color = backend.color_allocator().get_border_pixel_of(scheme)?;
            backend
                .window_ops()
                .set_decoration_style(client.win, x11_bw, border_color)?;
        }
        Ok(())
    }

    pub(super) fn move_window(
        &mut self,
        backend: &mut dyn Backend,
        win: WindowId,
        x: i32,
        y: i32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        backend.window_ops().set_position(win, x, y)?;
        Ok(())
    }
}

#[cfg(test)]
mod maintenance_tick_tests {
    #[test]
    fn compositor_scene_discards_old_windows_before_a_wallpaper_only_frame() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let jwm = super::Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut frame = super::Frame::default();
        frame.scene.push((123, 0, 0, 800, 600));
        frame.system_windows.push((321, 0, 0, 800, 32));
        frame
            .secondary_bar_wins
            .insert(super::WindowId::from_raw(321));
        frame
            .closing_scratchpads
            .insert(super::ClientKey::default());
        let capacity = frame.scene.capacity();
        jwm.build_compositor_scene_into(&backend, &Default::default(), &mut frame);
        assert!(frame.scene.is_empty());
        assert!(frame.system_windows.is_empty());
        assert!(frame.secondary_bar_wins.is_empty());
        assert!(frame.closing_scratchpads.is_empty());
        assert_eq!(frame.scene.capacity(), capacity);
    }

    /// The periodic connectivity re-read has to coalesce on the same "is a
    /// read actually running?" predicate the passive openers use. Keying it
    /// on the handle alone reads as harmless — the slot is empty almost all
    /// the time — but a job whose thread the OS refused never publishes and
    /// never clears the slot, so that guard latches shut and the session
    /// stops re-reading Wi-Fi and Bluetooth entirely. Driving the tick for
    /// real would fork `nmcli`, so the pin is textual: the needles are
    /// assembled at runtime and the haystack is this one function body, so
    /// neither can match this test.
    #[test]
    fn the_periodic_connectivity_read_coalesces_on_the_shared_guard() {
        const SOURCE: &str = include_str!("rendering.rs");
        let body = SOURCE
            .split_once("fn tick_animations")
            .expect("the maintenance tick")
            .1
            .split_once("fn build_compositor_scene")
            .expect("the function after it")
            .0;
        let bare_handle = format!("connectivity_poll{}", ".is_none()");
        assert!(
            !body.contains(&bare_handle),
            "the tick's connectivity guard is back on the bare handle"
        );
        let shared_guard = format!("{}()", "ensure_connectivity_refresh");
        assert!(
            body.contains(&shared_guard),
            "the tick no longer asks for a periodic connectivity read"
        );
    }

    #[test]
    fn disabling_the_compositor_refreshes_native_chrome_before_the_root_picture() {
        const SOURCE: &str = include_str!("rendering.rs");
        let body = SOURCE
            .split_once("fn set_compositor_enabled_reconciled")
            .expect("compositor hand-off")
            .1
            .split_once("fn sync_window_groups")
            .expect("the function after it")
            .0;
        assert!(
            body.contains("refresh_native_presentation(backend)"),
            "compositor-off must re-apply BorderPixel and the root cursor"
        );
        assert!(
            body.contains("ensure_native_root_wallpaper(backend)"),
            "compositor-off must still install the native root picture"
        );
    }
}
