use crate::backend::api::Backend;
use crate::config::CONFIG;
use crate::core::layout::LayoutEnum;
use crate::core::models::{LayoutDefaults, MonitorKey, Pertag, WMMonitor};
use log::{error, info, warn};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use smallvec::SmallVec;
use std::io;
use std::os::fd::AsFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xbar_core::SharedEventNotifier;
use xbar_core::shared_structures::SharedRingBufferOptions;

use super::Jwm;
use super::update_readiness::UpdateReadinessHub;

const BAR_MAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const BAR_MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
const BAR_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const BAR_HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// POSIX shared-memory path for a monitor's status bar ring buffer.
///
/// Names include this compositor's PID so a nested or test JWM that inherits
/// the host session's `XDG_RUNTIME_DIR` does not fight the host over
/// `/dev/shm/jwm_bar_mon_{monitor}` and enter the 30s retry loop.
/// The tiling defaults new tags start from, as configured.
pub(crate) fn configured_layout_defaults(cfg: &crate::config::Config) -> LayoutDefaults {
    LayoutDefaults {
        m_fact: cfg.m_fact(),
        n_master: cfg.n_master(),
        gap: cfg.layout_gap(),
    }
}

pub(crate) fn secondary_bar_shared_memory_path(monitor_id: i32) -> String {
    format!("/dev/shm/jwm_bar_p{}_mon_{monitor_id}", std::process::id())
}

/// Pre-PID-isolation path kept only so a compositor can unlink stale flinks.
pub(crate) fn legacy_secondary_bar_shared_memory_path(monitor_id: i32) -> String {
    format!("/dev/shm/jwm_bar_mon_{monitor_id}")
}

/// Best-effort unlink of pre-PID-isolation bar shared-memory flinks.
pub(crate) fn remove_legacy_secondary_bar_shared_memory(monitor_id: i32) {
    let legacy_path = legacy_secondary_bar_shared_memory_path(monitor_id);
    let current_path = secondary_bar_shared_memory_path(monitor_id);
    if legacy_path == current_path {
        return;
    }
    if let Err(error) = std::fs::remove_file(&legacy_path) {
        if error.kind() != io::ErrorKind::NotFound {
            warn!("Could not remove legacy status-bar shared memory {legacy_path}: {error}");
        }
    }
}

fn min_bar_wakeup(left: Option<Duration>, right: Option<Duration>) -> Option<Duration> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn install_bar_command_notifier(
    readiness: Option<&UpdateReadinessHub>,
    ring_buffer: &Arc<xbar_core::shared_structures::SharedRingBuffer>,
    monitor_id: i32,
) -> Option<SharedEventNotifier> {
    let readiness = readiness?;
    let notifier = match SharedEventNotifier::for_commands(Arc::clone(ring_buffer), true) {
        Ok(notifier) => notifier,
        Err(error) => {
            warn!(
                "Could not create command notifier for bar {monitor_id}; retaining timer fallback: {error}"
            );
            return None;
        }
    };
    if let Err(error) = readiness.register(notifier.as_fd()) {
        warn!(
            "Could not register command notifier for bar {monitor_id}; retaining timer fallback: {error}"
        );
        return None;
    }
    Some(notifier)
}

/// Stop and reap a secondary bar through its owning `Child` handle.
///
/// `Child::kill` only sends SIGKILL; dropping the handle immediately afterwards
/// can therefore leave a zombie. Give the bar a bounded opportunity to handle
/// SIGTERM, then force it down and synchronously collect the exit status.
pub(super) fn terminate_secondary_bar_child(
    child: &mut Child,
    terminate_timeout: Duration,
) -> io::Result<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }

    let pid = Pid::from_raw(child.id() as i32);
    let _ = signal::kill(pid, Signal::SIGTERM);
    let deadline = Instant::now() + terminate_timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep(BAR_EXIT_POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }

    match child.kill() {
        Ok(()) => loop {
            match child.wait() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        },
        Err(kill_error) => match child.try_wait()? {
            Some(status) => Ok(status),
            None => Err(kill_error),
        },
    }
}

/// The command that starts monitor `monitor_id`'s status bar on the ring
/// buffer at `shared_path`: its environment, its stdio and its signal mask.
fn secondary_bar_command(bar_name: &str, shared_path: &str, monitor_id: i32) -> Command {
    secondary_bar_command_with_environment(
        bar_name,
        shared_path,
        monitor_id,
        &crate::child_environment::current_or_default(),
    )
}

/// Have the kernel stop the bar when this window manager dies.
///
/// A bar draws state that only this WM publishes, so once the WM is gone it
/// can only show a frozen past. Normal exit and JWM's own restart stop bars
/// in cleanup, but nothing runs on a SIGTERM -- JWM installs no handler, and
/// `jwm-tool daemon`'s restart sends exactly that, then SIGKILL -- or on a
/// crash. After one such restart the old bars kept running, reparented to
/// init, mapped over the new ones and redrawing for four hours.
///
/// The signal fires when the spawning *thread* ends. Bars are spawned on the
/// event thread, which lives as long as the process, and `exec` (JWM's own
/// restart) does not end it, so this cannot fire early.
fn stop_with_window_manager(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let window_manager = std::process::id();
        // SAFETY: prctl and getppid are async-signal-safe and only touch the
        // forked child's own state; the errors built here do not allocate.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // The WM may have died between fork and prctl, in which case
                // the signal will never come; do not start an orphan.
                if libc::getppid().cast_unsigned() != window_manager {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

fn secondary_bar_command_with_environment(
    bar_name: &str,
    shared_path: &str,
    monitor_id: i32,
    environment: &crate::child_environment::ChildEnvironment,
) -> Command {
    let mut command = Command::new(bar_name);
    command.arg(shared_path);

    // Set environment variables
    if let Ok(v) = environment.var("WAYLAND_DISPLAY") {
        command.env("WAYLAND_DISPLAY", v);
    }
    if let Ok(v) = std::env::var("XDG_RUNTIME_DIR") {
        command.env("XDG_RUNTIME_DIR", v);
    }

    // Tell the bar which monitor it belongs to (for bar's internal use)
    command.env("JWM_MONITOR_ID", monitor_id.to_string());

    // Set empty to prevent GLib auto-discovery of $XDG_RUNTIME_DIR/bus.
    // env_remove is NOT sufficient: GIO falls back to the well-known
    // systemd socket when the var is unset, and on exec-restart the old
    // bar's GtkApplication name may still be registered — causing the new
    // instance to hang in single-instance activation.
    command.env("DBUS_SESSION_BUS_ADDRESS", "");
    command.env("GTK_IM_MODULE", "none");
    command.env("QT_IM_MODULE", "none");
    command.env("XMODIFIERS", "");
    command.env("GTK_A11Y", "none");
    command.env("NO_AT_BRIDGE", "1");

    // Disable GPU paths in GDK and GSK.
    // GSK_RENDERER=cairo prevents GTK4's widget pipeline from using GL.
    // GDK_DISABLE=gl,vulkan,dmabuf prevents GDK from binding zwp_linux_dmabuf_v1
    // and sending get_default_feedback() — a path independent of GL that hangs
    // in unprivileged DRM sessions where the compositor can't provide valid
    // dmabuf feedback without DRM master.  Forces pure wl_shm buffer allocation.
    if std::env::var_os("GSK_RENDERER").is_none() {
        command.env("GSK_RENDERER", "cairo");
    }
    command.env("GDK_DISABLE", "gl,vulkan,dmabuf");
    // In a Wayland session DISPLAY is owned by the backend's XWayland
    // registry, not libc's inherited environment. Keep the companion bars
    // on this session's server while preserving explicit toolkit overrides.
    environment.apply(&mut command);

    // Spawned from the event thread, whose SIGCHLD stays blocked for the run
    // loop's signalfd; std would hand the bar that mask. Only the mask is
    // reset: the bar stays in JWM's session (no `setsid`).
    crate::external_command::unblock_sigchld_in_child(&mut command);
    stop_with_window_manager(&mut command);

    command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command
}

fn configure_tauri_buffer_transport(command: &mut Command, x11: bool, nvidia_drm: bool) {
    let tauri_bar = std::path::Path::new(command.get_program())
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "tauri_leptos_bar"
                    | "tauri_react_bar"
                    | "tauri_solid_bar"
                    | "tauri_svelte_bar"
                    | "tauri_vue_bar"
                    | "tauri_yew_bar"
            )
        });
    if !x11 || !nvidia_drm || !tauri_bar {
        return;
    }
    let overrides = [
        "WEBKIT_DMABUF_RENDERER_FORCE_SHM",
        "WEBKIT_DISABLE_DMABUF_RENDERER",
        "WEBKIT_DISABLE_COMPOSITING_MODE",
    ];
    if overrides.iter().any(|name| {
        command.get_envs().any(|(key, _)| key == *name) || std::env::var_os(name).is_some()
    }) {
        return;
    }

    // WebKit's GBM allocator can fall back to kms_swrast on NVIDIA X11
    // sessions without DRM KMS. CREATE_DUMB then fails on the render node,
    // leaving an initialized but blank WebView. Shared-memory transport
    // avoids that allocator while retaining WebKit's accelerated compositor.
    command.env("WEBKIT_DMABUF_RENDERER_FORCE_SHM", "1");
    info!("Using WebKit shared-memory buffer transport for NVIDIA X11 status bar");
}

impl Jwm {
    /// Use exactly the same ordered set for deadlines and launches. A hidden
    /// tag keeps an existing child (and its health check), but cannot start
    /// or restart one. Switching tags or toggling the bar wakes the WM.
    /// Queried on every poll: keep up to four outputs inline without imposing
    /// a monitor limit on larger configurations.
    fn secondary_bar_targets(&self, executable: &str) -> SmallVec<[(i32, bool); 4]> {
        if executable.trim().is_empty() {
            return SmallVec::new();
        }
        let mut targets: SmallVec<[_; 4]> = self
            .state
            .monitors
            .values()
            .filter_map(|monitor| {
                let wanted = monitor.wants_status_bar();
                (wanted || self.secondary_bars.contains_key(&monitor.num))
                    .then_some((monitor.num, wanted))
            })
            .collect();
        targets.sort_unstable_by_key(|&(id, _)| id);
        targets
    }

    pub(crate) fn secondary_bar_next_wakeup(&self, now: Instant) -> Option<Duration> {
        let targets = self.secondary_bar_targets(CONFIG.load().status_bar_name());
        if self
            .secondary_bars
            .keys()
            .any(|id| targets.binary_search_by_key(id, |&(n, _)| n).is_err())
        {
            return Some(Duration::ZERO);
        }

        // Health checks are independent of sequential creation: an exited
        // later bar must be reaped even while an earlier one is still mapping.
        let mut next = self
            .secondary_bars
            .values()
            .map(|bar| bar.next_health_check.saturating_duration_since(now))
            .min();

        for (monitor_id, _) in targets {
            if let Some(retry_at) = self.secondary_bar_retry_after.get(&monitor_id) {
                let remaining = retry_at.saturating_duration_since(now);
                next = min_bar_wakeup(next, Some(remaining));
                if !remaining.is_zero() {
                    // A backoff does not block later monitors in the current
                    // supervisor, so continue modelling that exact behavior.
                    continue;
                }
                return Some(Duration::ZERO);
            }

            let Some(bar) = self.secondary_bars.get(&monitor_id) else {
                return Some(Duration::ZERO);
            };
            if bar
                .client_key
                .is_some_and(|client_key| !self.state.clients.contains_key(client_key))
            {
                return Some(Duration::ZERO);
            }
            if bar.window.is_none() {
                let map_deadline = bar
                    .last_spawn
                    .checked_add(BAR_MAP_TIMEOUT)
                    .unwrap_or(bar.last_spawn)
                    .saturating_duration_since(now);
                next = min_bar_wakeup(next, Some(map_deadline));
                // Sequential creation stops behind the first not-yet-mapped
                // bar; a later missing bar must not create a permanent ZERO.
                break;
            }
        }
        next
    }

    pub(super) fn unregister_secondary_bar_readiness(&self, bar: &super::SecondaryBarInstance) {
        if let Some(notifier) = bar.command_notifier.as_ref() {
            if let Some(readiness) = self.update_readiness.as_ref()
                && let Err(error) = readiness.unregister(notifier.as_fd())
            {
                warn!(
                    "Could not unregister command notifier for bar {}: {error}",
                    bar.monitor_id
                );
            }
            notifier.request_shutdown();
        }
    }

    #[cfg(test)]
    pub(super) fn createmon(&mut self, show_bar: bool) -> WMMonitor {
        // Test helpers and call sites without an output identity seed by
        // monitor index only.
        self.createmon_seeded(show_bar, None)
    }

    /// Construct a monitor and seed per-tag layouts by the output's
    /// `stable_key` / connector when `updategeom` or `add_monitor` knows it.
    pub(super) fn createmon_seeded(
        &mut self,
        show_bar: bool,
        connector: Option<&str>,
    ) -> WMMonitor {
        // IPC, secondary bars and saved layouts address this number for the
        // monitor's lifetime. After a non-tail unplug even an enumeration
        // fallback must fill a hole instead of colliding with a survivor.
        let num = super::monitor::lowest_unused_monitor_num(
            self.state.monitors.values().map(|monitor| &monitor.num),
        );
        self.createmon_numbered(show_bar, num, connector)
    }

    /// A monitor that will answer to `num`: saved per-tag layouts are keyed
    /// by connector when known (and by monitor number as fallback), so they
    /// are seeded from the number — and identity — the monitor really gets.
    /// After a hot-unplug that number is the lowest free one, not the list
    /// length.
    pub(super) fn createmon_numbered(
        &mut self,
        show_bar: bool,
        num: i32,
        connector: Option<&str>,
    ) -> WMMonitor {
        // info!("[createmon]");
        let cfg = CONFIG.load();
        let mut m: WMMonitor = WMMonitor::new();
        m.tag_set[0] = 1;
        m.tag_set[1] = 1;
        m.layout_defaults = configured_layout_defaults(&cfg);
        m.layout.m_fact = m.layout_defaults.m_fact;
        m.layout.n_master = m.layout_defaults.n_master;
        m.layout.gap = m.layout_defaults.gap;
        m.lt = Rc::new(LayoutEnum::FIBONACCI);
        m.prev_lt = Rc::new(LayoutEnum::TILE);
        m.lt_symbol = m.lt.symbol().to_string();
        m.pertag = Some(Pertag::new(show_bar, cfg.tags_length()));
        // SAFETY: pertag was just set to Some on the line above
        let ref_pertag = m.pertag.as_mut().expect("pertag just initialized");
        ref_pertag.cur_tag = 1;
        ref_pertag.prev_tag = 1;
        let default_lt = m.lt.clone();
        let default_prev_lt = m.prev_lt.clone();
        for i in 0..=cfg.tags_length() {
            ref_pertag.n_masters[i] = m.layout.n_master;
            ref_pertag.m_facts[i] = m.layout.m_fact;
            ref_pertag.gaps[i] = m.layout.gap;

            ref_pertag.lts[i] = default_lt.clone();
            ref_pertag.prev_lts[i] = default_prev_lt.clone();
        }
        // Saved per-tag layouts land on top of those defaults, keyed by
        // connector when known else by monitor number.
        m.num = num;
        crate::jwm::layout::persist::seed_pertag_from_config(&mut m, num, &cfg, connector);
        info!("[createmon]: {}", m);
        return m;
    }

    pub(crate) fn poll_secondary_bar_children(
        &mut self,
        backend: &mut dyn Backend,
        now: Instant,
        force: bool,
    ) {
        let mut failures = Vec::new();
        for (&monitor_id, bar) in &mut self.secondary_bars {
            if !force && now < bar.next_health_check {
                continue;
            }
            bar.next_health_check = now + BAR_HEALTH_CHECK_INTERVAL;
            let reason = match bar.child.try_wait() {
                Ok(Some(status)) => Some(format!("exited: {status}")),
                Ok(None) => None,
                Err(error) => Some(format!("try_wait failed: {error}")),
            };
            if let Some(reason) = reason {
                failures.push((monitor_id, reason));
            }
        }
        for (monitor_id, reason) in failures {
            info!("Bar for monitor {monitor_id} failed: {reason}");
            self.handle_secondary_bar_failure(backend, monitor_id, now, &reason);
        }
    }

    pub(super) fn dirtomon(&mut self, dir: &i32) -> Option<MonitorKey> {
        let selected_monitor_key = self.state.sel_mon?;
        let count = self.state.monitor_order.len();
        if count == 0 {
            return None;
        }
        let current_index = self
            .state
            .monitor_order
            .iter()
            .position(|&key| key == selected_monitor_key)?;
        // A locked monitor is not somewhere the selection can land, so the
        // direction keys step over its shade to the next usable screen.
        // Walking the whole ring means the last candidate is the monitor we
        // started on, which is unlocked and makes the step a no-op — better
        // than reporting no monitor at all.
        (1..=count).find_map(|step| {
            let index = if *dir > 0 {
                (current_index + step) % count
            } else {
                (current_index + count * 2 - step) % count
            };
            let key = self.state.monitor_order[index];
            (!self.monitor_key_is_locked(key)).then_some(key)
        })
    }

    pub(super) fn ensure_secondary_bars_running(
        &mut self,
        backend: &mut dyn Backend,
        now: Instant,
    ) {
        self.poll_secondary_bar_children(backend, now, false);
        let config = CONFIG.load();
        let targets = self.secondary_bar_targets(config.status_bar_name());

        // Retire orphaned bars before the sequential creation barrier. A
        // still-mapping earlier bar returns from the loop below; leaving this
        // cleanup after it would make the orphan's immediate deadline
        // permanently due without ever consuming it.
        let removed_monitors: Vec<_> = self
            .secondary_bars
            .keys()
            .copied()
            .filter(|id| targets.binary_search_by_key(id, |&(n, _)| n).is_err())
            .collect();
        for monitor in removed_monitors {
            let _ = self.retire_secondary_bar(backend, monitor);
        }
        // Retain a hidden monitor's backoff. Rapid tag switching must not
        // bypass a failing process's retry delay.
        let connected = |id: &i32| self.state.monitors.values().any(|m| m.num == *id);
        self.secondary_bar_failures.retain(|id, _| connected(id));
        self.secondary_bar_retry_after.retain(|id, _| connected(id));

        // Sequential creation: only create the next bar if all previous bars are managed
        for (mon_id, visible) in targets {
            if let Some(&retry_after) = self.secondary_bar_retry_after.get(&mon_id) {
                if now < retry_after {
                    continue;
                }
                self.secondary_bar_retry_after.remove(&mon_id);
            }

            // A resolution change can clamp the physical thickness even when
            // the config did not change. Restart only when that effective
            // process setting differs; ordinary output moves stay in-place.
            let wanted = self.secondary_bar_launch_config(&config, mon_id);
            if self
                .secondary_bars
                .get(&mon_id)
                .is_some_and(|bar| bar.launch_config != wanted)
            {
                self.retire_secondary_bar(backend, mon_id);
                if !visible {
                    continue;
                }
                self.pending_bar_updates.insert(mon_id);
            }

            // Check if this bar already exists
            if self.secondary_bars.contains_key(&mon_id) {
                let mut remove_reason: Option<String> = None;
                let mut waiting_for_map = false;
                let lost_managed_window = self
                    .secondary_bars
                    .get(&mon_id)
                    .and_then(|bar| bar.client_key)
                    .is_some_and(|client_key| !self.state.clients.contains_key(client_key));

                if let Some(bar) = self.secondary_bars.get(&mon_id) {
                    if lost_managed_window {
                        remove_reason = Some("managed bar window disappeared".to_owned());
                    } else if bar.window.is_none() {
                        // If it never maps a window, treat it as a failed bar
                        // after a short grace period and keep the WM running.
                        if now.saturating_duration_since(bar.last_spawn) >= BAR_MAP_TIMEOUT {
                            remove_reason = Some(format!(
                                "did not map a window within {}s",
                                BAR_MAP_TIMEOUT.as_secs()
                            ));
                        } else {
                            waiting_for_map = true;
                        }
                    }
                }

                if let Some(reason) = remove_reason {
                    info!("Bar for monitor {} failed: {}", mon_id, reason);
                    self.handle_secondary_bar_failure(backend, mon_id, now, &reason);
                    continue;
                }

                if waiting_for_map {
                    return;
                }

                // This bar is managed, continue to check next
                continue;
            }

            // Bar doesn't exist, create it
            info!("Creating bar for monitor {} (sequential creation)", mon_id);
            self.spawn_secondary_bar(mon_id, now);
            // Only create one at a time, stop here
            return;
        }
    }

    /// Apply the common cleanup/backoff policy after a managed bar fails.
    /// Whether failure was an observed exit, lost window, or map timeout, the
    /// owning `Child` is terminated and reaped before its bar entry is dropped.
    pub(super) fn handle_secondary_bar_failure(
        &mut self,
        backend: &mut dyn Backend,
        monitor_id: i32,
        now: Instant,
        reason: &str,
    ) {
        if let Some(mut bar) = self.secondary_bars.remove(&monitor_id) {
            self.unregister_secondary_bar_readiness(&bar);
            if let Err(error) = terminate_secondary_bar_child(&mut bar.child, Duration::ZERO) {
                warn!(
                    "Could not stop and reap failed bar on monitor {}: {}",
                    monitor_id, error
                );
            }
            remove_legacy_secondary_bar_shared_memory(monitor_id);
        }
        if !self.shared_shell_owns_monitor_dock(monitor_id) {
            self.clear_minimized_dock_for_monitor(backend, monitor_id);
        }
        self.note_secondary_bar_failure(monitor_id, now, reason);
    }

    pub(super) fn retire_disconnected_bar(
        &mut self,
        backend: &mut dyn Backend,
        monitor_id: i32,
    ) -> Option<crate::core::models::ClientKey> {
        self.clear_minimized_dock_for_monitor(backend, monitor_id);
        self.minimized_projection_epochs.remove(&monitor_id);
        self.reconciled_minimized_target_generations
            .remove(&monitor_id);
        self.retire_secondary_bar(backend, monitor_id)
    }

    fn shared_shell_owns_monitor_dock(&self, monitor_id: i32) -> bool {
        CONFIG.load().desktop_shell_enabled()
            && self.desktop_shell.reserves_space()
            && self.get_monitor_by_id(monitor_id).is_some()
    }

    /// Permanently retire the bar for an output that no longer exists.
    /// Unlike a crash, this is not retried and must also remove its managed
    /// Dock client before monitor migration can attach that bar to another
    /// output. Returns the retired client key so monitor ownership cleanup can
    /// explicitly keep it out of the reassignment set even if unmanage reports
    /// a late backend error.
    pub(super) fn retire_secondary_bar(
        &mut self,
        backend: &mut dyn Backend,
        monitor_id: i32,
    ) -> Option<crate::core::models::ClientKey> {
        // The shared shell owns a different set of controls. Replacing only
        // the top frontend must not retire its Dock targets, preview lease or
        // projection generation. A disconnected output still retires all state.
        if !self.shared_shell_owns_monitor_dock(monitor_id) {
            self.clear_minimized_dock_for_monitor(backend, monitor_id);
            self.minimized_projection_epochs.remove(&monitor_id);
            self.reconciled_minimized_target_generations
                .remove(&monitor_id);
        }
        self.pending_bar_updates.remove(&monitor_id);
        self.secondary_bar_failures.remove(&monitor_id);
        self.secondary_bar_retry_after.remove(&monitor_id);

        let Some(mut bar) = self.secondary_bars.remove(&monitor_id) else {
            return None;
        };
        self.unregister_secondary_bar_readiness(&bar);
        let retired_client = bar.client_key;

        if let Some(client_key) = bar.client_key
            && self.state.clients.contains_key(client_key)
            && let Err(error) = self.unmanage(backend, Some(client_key), true)
        {
            warn!(
                "Could not unmanage retired bar client on monitor {}: {}",
                monitor_id, error
            );
        }

        if let Err(error) = terminate_secondary_bar_child(&mut bar.child, Duration::ZERO) {
            warn!(
                "Could not stop and reap retired bar on monitor {}: {}",
                monitor_id, error
            );
        }
        remove_legacy_secondary_bar_shared_memory(monitor_id);

        retired_client
    }

    pub(super) fn note_secondary_bar_failure(
        &mut self,
        monitor_id: i32,
        now: Instant,
        reason: &str,
    ) {
        let failures = self.secondary_bar_failures.entry(monitor_id).or_insert(0);
        *failures = failures.saturating_add(1);

        let delay_secs = match *failures {
            0 | 1 => 5,
            2 => 10,
            3 => 30,
            _ => BAR_MAX_RETRY_DELAY.as_secs(),
        };
        let delay = std::time::Duration::from_secs(delay_secs).min(BAR_MAX_RETRY_DELAY);
        self.secondary_bar_retry_after
            .insert(monitor_id, now + delay);

        warn!(
            "Secondary bar for monitor {} failed ({}); retrying in {}s (failure #{})",
            monitor_id,
            reason,
            delay.as_secs(),
            failures
        );
    }

    pub(super) fn spawn_secondary_bar(&mut self, monitor_id: i32, now: Instant) {
        let shared_path = secondary_bar_shared_memory_path(monitor_id);
        remove_legacy_secondary_bar_shared_memory(monitor_id);

        // JWM is the single supervisor for per-monitor bar buffers. Reclaim a
        // mapping whose creator died before Drop could unlink its flink, then
        // atomically create a replacement.
        let ring_buffer = match SharedRingBufferOptions::new()
            // A full minimized shelf publishes one shelf anchor plus up to
            // MAX_MINIMIZED_WINDOWS item anchors. Leave headroom for hover
            // and restore commands while that geometry snapshot is queued.
            .command_capacity(32)
            .reclaim_stale(true)
            .open_or_create(&shared_path)
        {
            Ok(rb) => rb,
            Err(e) => {
                remove_legacy_secondary_bar_shared_memory(monitor_id);
                let reason = format!("shared-memory setup failed: {e}");
                error!(
                    "Failed to prepare shared memory for monitor {}: {}",
                    monitor_id, e
                );
                self.note_secondary_bar_failure(monitor_id, now, &reason);
                return;
            }
        };

        // open_or_create only returns a non-creator when another live
        // supervisor still owns this monitor's buffer. Do not attach a second
        // bar to it; wait for the normal retry path instead.
        if !ring_buffer.is_creator() {
            remove_legacy_secondary_bar_shared_memory(monitor_id);
            let reason = format!(
                "shared memory is owned by live creator process {}",
                ring_buffer.creator_pid()
            );
            self.note_secondary_bar_failure(monitor_id, now, &reason);
            return;
        }

        let cfg = CONFIG.load();
        let mut command = secondary_bar_command(cfg.status_bar_name(), &shared_path, monitor_id);
        configure_tauri_buffer_transport(
            &mut command,
            matches!(self.runtime_backend.as_str(), "x11rb" | "xcb"),
            std::path::Path::new("/sys/module/nvidia_drm").is_dir(),
        );
        let launch_config = self.secondary_bar_launch_config(&cfg, monitor_id);
        if launch_config.shell_owned {
            command.env(
                "JWM_DESKTOP_SHELL",
                if cfg.desktop_shell_enabled() {
                    "1"
                } else {
                    "0"
                },
            );
        }
        command.env("JWM_BAR_POSITION", launch_config.edge.as_str());
        command.env("JWM_BAR_THICKNESS", launch_config.thickness.to_string());
        command.env("JWM_BAR_LAYOUT", launch_config.layout.as_str());
        command.env(
            "JWM_BAR_PADDING",
            cfg.status_bar_padding().max(0).to_string(),
        );
        // A Wayland layer surface needs its output before its first commit.
        // Pass the initial rectangle without making later moves restart the bar.
        if let Some(output) = launch_config
            .output
            .or_else(|| self.secondary_bar_output(monitor_id))
        {
            command.env("JWM_BAR_OUTPUT_X", output.x.to_string());
            command.env("JWM_BAR_OUTPUT_Y", output.y.to_string());
            command.env("JWM_BAR_OUTPUT_WIDTH", output.w.max(1).to_string());
            command.env("JWM_BAR_OUTPUT_HEIGHT", output.h.max(1).to_string());
        }

        // Spawn the process
        match command.spawn() {
            Ok(child) => {
                let pid = child.id();
                info!(
                    "Spawned secondary bar for monitor {} (PID: {})",
                    monitor_id, pid
                );

                let ring_buffer = Arc::new(ring_buffer);
                let command_notifier = install_bar_command_notifier(
                    self.update_readiness.as_ref(),
                    &ring_buffer,
                    monitor_id,
                );

                let bar_instance = super::SecondaryBarInstance {
                    monitor_id,
                    launch_config,
                    last_strut: None,
                    tag_targets: Default::default(),
                    shmem: ring_buffer,
                    command_notifier,
                    pid,
                    child,
                    client_key: None,
                    window: None,
                    has_focus: false,
                    last_spawn: now,
                    next_health_check: now + BAR_HEALTH_CHECK_INTERVAL,
                };

                self.secondary_bars.insert(monitor_id, bar_instance);
            }
            Err(e) => {
                remove_legacy_secondary_bar_shared_memory(monitor_id);
                let reason = format!("process spawn failed: {e}");
                error!(
                    "Failed to spawn secondary bar for monitor {}: {}",
                    monitor_id, e
                );
                self.note_secondary_bar_failure(monitor_id, now, &reason);
            }
        }
    }

    fn secondary_bar_launch_config(
        &self,
        config: &crate::config::Config,
        monitor_id: i32,
    ) -> super::types::BarLaunchConfig {
        self.secondary_bar_output(monitor_id).map_or_else(
            || super::types::BarLaunchConfig::for_monitor(config, monitor_id),
            |output| super::types::BarLaunchConfig::for_output(config, monitor_id, output),
        )
    }

    fn secondary_bar_output(&self, monitor_id: i32) -> Option<crate::core::types::Rect> {
        let key = self.get_monitor_by_id(monitor_id)?;
        let geometry = &self.state.monitors.get(key)?.geometry;
        (geometry.m_w > 0 && geometry.m_h > 0).then(|| {
            crate::core::types::Rect::new(geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h)
        })
    }

    /// A config reload changes every affected output atomically from the
    /// compositor's point of view. Retire the old process and its Dock anchors
    /// before the supervisor remaps the new orientation. Per-tag visibility
    /// remains monitor state and therefore survives the frontend restart.
    pub(crate) fn reconcile_secondary_bar_configuration(&mut self, backend: &mut dyn Backend) {
        let cfg = CONFIG.load();
        let changed: Vec<_> = self
            .secondary_bars
            .iter()
            .filter_map(|(&monitor, bar)| {
                let wanted = self.secondary_bar_launch_config(&cfg, monitor);
                (bar.launch_config != wanted).then_some(monitor)
            })
            .collect();
        for monitor in changed {
            info!("Restarting status bar on monitor {monitor} for updated placement");
            self.retire_secondary_bar(backend, monitor);
            self.pending_bar_updates.insert(monitor);
        }
        // Padding and root extents may change with an otherwise identical
        // native surface. Force one strut refresh; steady-state arrange stays
        // free of property updates.
        for bar in self.secondary_bars.values_mut() {
            bar.last_strut = None;
        }
    }

    pub(super) fn flush_pending_bar_updates(&mut self) {
        if self.pending_bar_updates.is_empty() {
            return;
        }

        // Take one batch so updates marked while publishing belong to the next
        // pass. A monitor whose bar has not been spawned yet stays pending:
        // focus can now call this method directly during early startup, before
        // the normal supervisor/update ordering has created every bar.
        let pending = std::mem::take(&mut self.pending_bar_updates);
        for mon_id in pending {
            if let Some(mon_key) = self.get_monitor_by_id(mon_id) {
                if !self.is_bar_visible_on_mon(mon_key) {
                    continue;
                }
                if !self.secondary_bars.contains_key(&mon_id) {
                    self.pending_bar_updates.insert(mon_id);
                    continue;
                }
                self.update_bar_message_for_monitor(Some(mon_key));

                // Send message to this monitor's bar via shared memory
                if let Some(bar) = self.secondary_bars.get_mut(&mon_id) {
                    // Bar state is an authoritative snapshot, not an event
                    // stream. If a slow bar fills its ring, preserving an old
                    // title/Dock list while silently dropping the newest one
                    // is the wrong failure mode; overwrite the oldest unread
                    // snapshot so `try_read_latest_message` always converges.
                    if let Err(error) = bar.shmem.write_message_overwrite(&self.message) {
                        log::warn!(
                            "failed to publish status-bar snapshot for monitor {mon_id}: {error}"
                        );
                    }
                }
            }
        }
    }

    pub(super) fn switch_to_monitor(
        &mut self,
        backend: &mut dyn Backend,
        target_monitor_key: MonitorKey,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.handle_monitor_switch_by_key(backend, Some(target_monitor_key))
    }
}

#[cfg(test)]
mod secondary_bar_shared_path_tests {
    use super::{
        legacy_secondary_bar_shared_memory_path, remove_legacy_secondary_bar_shared_memory,
        secondary_bar_shared_memory_path,
    };

    #[test]
    fn paths_are_scoped_to_this_compositor_and_monitor() {
        let mon0 = secondary_bar_shared_memory_path(0);
        let mon1 = secondary_bar_shared_memory_path(1);
        assert_ne!(mon0, mon1);
        assert_eq!(
            mon0,
            format!("/dev/shm/jwm_bar_p{}_mon_0", std::process::id())
        );
        assert_ne!(mon0, "/dev/shm/jwm_bar_mon_0");
    }

    #[test]
    fn monitor_id_stays_the_final_path_segment_for_bar_frontends() {
        let path = secondary_bar_shared_memory_path(7);
        let monitor = path
            .split('_')
            .next_back()
            .and_then(|value| value.parse::<i32>().ok())
            .expect("parse monitor suffix");
        assert_eq!(monitor, 7);
    }

    #[test]
    fn legacy_paths_stay_distinct_from_pid_scoped_names() {
        assert_eq!(
            legacy_secondary_bar_shared_memory_path(3),
            "/dev/shm/jwm_bar_mon_3"
        );
        assert_ne!(
            legacy_secondary_bar_shared_memory_path(3),
            secondary_bar_shared_memory_path(3)
        );
    }

    #[test]
    fn legacy_shared_memory_cleanup_is_best_effort() {
        remove_legacy_secondary_bar_shared_memory(99);
    }
}

#[cfg(test)]
mod secondary_bar_child_tests {
    #[test]
    fn tauri_bars_use_shm_on_nvidia_x11_only() {
        use std::ffi::OsStr;

        for bar in [
            "tauri_leptos_bar",
            "tauri_react_bar",
            "tauri_solid_bar",
            "tauri_svelte_bar",
            "tauri_vue_bar",
            "tauri_yew_bar",
            "/opt/jwm/tauri_leptos_bar",
            "tao_glow_bar",
        ] {
            for (x11, nvidia) in [(true, true), (true, false), (false, true)] {
                let mut command = std::process::Command::new(bar);
                super::configure_tauri_buffer_transport(&mut command, x11, nvidia);
                let value = command
                    .get_envs()
                    .find(|(name, _)| *name == "WEBKIT_DMABUF_RENDERER_FORCE_SHM");
                if x11 && nvidia && bar != "tao_glow_bar" {
                    assert_eq!(value.unwrap().1, Some(OsStr::new("1")), "{bar}");
                } else {
                    assert!(value.is_none(), "{bar}: x11={x11}, nvidia={nvidia}");
                }
            }
        }
    }

    #[test]
    fn tauri_buffer_transport_preserves_explicit_webkit_choices() {
        for name in [
            "WEBKIT_DMABUF_RENDERER_FORCE_SHM",
            "WEBKIT_DISABLE_DMABUF_RENDERER",
            "WEBKIT_DISABLE_COMPOSITING_MODE",
        ] {
            for value in [Some("0"), Some("1"), Some(""), None] {
                let environment = crate::child_environment::ChildEnvironment::default();
                if let Some(value) = value {
                    environment.set(name, value);
                } else {
                    environment.remove(name);
                }
                let mut command = super::secondary_bar_command_with_environment(
                    "tauri_leptos_bar",
                    "/tmp/probe",
                    0,
                    &environment,
                );
                let before: Vec<_> = command
                    .get_envs()
                    .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
                    .collect();
                super::configure_tauri_buffer_transport(&mut command, true, true);
                let after: Vec<_> = command
                    .get_envs()
                    .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
                    .collect();
                assert_eq!(after, before, "{name}={value:?}");
            }
        }
    }

    /// A bar must not outlive the WM that spawned it. Spawning from a thread
    /// that then ends stands in for the WM dying: the parent-death signal is
    /// tied to the spawning thread.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bar_is_stopped_when_its_window_manager_dies() {
        use std::os::unix::process::ExitStatusExt;
        let environment = crate::child_environment::ChildEnvironment::default();
        let mut bar = std::thread::spawn(move || {
            // `sleep 30` stands in for the bar binary and its shm argument.
            super::secondary_bar_command_with_environment("sleep", "30", 0, &environment)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn stand-in bar")
        })
        .join()
        .expect("spawning thread");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let status = loop {
            if let Some(status) = bar.try_wait().expect("poll stand-in bar") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = bar.kill();
                let _ = bar.wait();
                panic!("the bar outlived the thread that spawned it");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn bar_uses_session_xwayland_display_without_overwriting_toolkit_choices() {
        use std::ffi::OsStr;
        let environment = crate::child_environment::ChildEnvironment::default();
        environment.set("DISPLAY", ":session-xwayland");
        environment.set("WAYLAND_DISPLAY", "wayland-session");
        environment.set("DBUS_SESSION_BUS_ADDRESS", "session-bus");
        let command = super::secondary_bar_command_with_environment(
            "tao_glow_bar",
            "/tmp/probe",
            0,
            &environment,
        );
        let values: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            values[OsStr::new("DISPLAY")],
            Some(OsStr::new(":session-xwayland"))
        );
        assert_eq!(
            values[OsStr::new("WAYLAND_DISPLAY")],
            Some(OsStr::new("wayland-session"))
        );
        assert_eq!(
            values[OsStr::new("DBUS_SESSION_BUS_ADDRESS")],
            Some(OsStr::new(""))
        );
        assert_eq!(
            values[OsStr::new("GDK_DISABLE")],
            Some(OsStr::new("gl,vulkan,dmabuf"))
        );
    }
    use super::*;
    use nix::poll::{PollFd, PollFlags, poll};
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static NEXT_RING: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn command_notifier_dynamically_joins_the_stable_hub() {
        let mut readiness = UpdateReadinessHub::new().unwrap();
        let stable = readiness.duplicate_fd().unwrap();
        let sequence = NEXT_RING.fetch_add(1, Ordering::Relaxed);
        let path = format!(
            "/tmp/jwm-bar-command-ready-{}-{sequence}",
            std::process::id()
        );
        let ring = Arc::new(
            SharedRingBufferOptions::new()
                .command_capacity(8)
                .adaptive_poll_spins(0)
                .create(&path)
                .unwrap(),
        );
        let notifier = install_bar_command_notifier(Some(&readiness), &ring, 3).unwrap();
        let sender =
            xbar_core::shared_structures::SharedRingBuffer::open_auto(&path, None).unwrap();

        assert!(
            sender
                .try_send_command(xbar_core::shared_structures::SharedCommand::view_tag(1, 3))
                .unwrap()
        );
        let mut descriptors = [PollFd::new(stable.as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut descriptors, 2_000u16).unwrap(), 1);

        notifier.drain().unwrap();
        assert!(ring.try_receive_command().unwrap().is_some());
        assert!(ring.try_receive_command().unwrap().is_none());
        thread::sleep(Duration::from_millis(25));
        let _ = notifier.drain();
        let _ = readiness.drain();
        assert_eq!(poll(&mut descriptors, 0u8).unwrap(), 0);

        readiness.unregister(notifier.as_fd()).unwrap();
        notifier.request_shutdown();
        ring.destroy().unwrap();
        drop(notifier);
    }

    /// Owns a spawned test child and guarantees it never outlives the test:
    /// the child is killed with SIGKILL and reaped on drop, including when
    /// the test panics before reaching its own cleanup.
    struct ReapOnDrop(Child);

    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Spawns a shell that ignores SIGTERM and burns CPU, mimicking a bar
    /// that refuses a polite shutdown. The loop is bounded by an iteration
    /// count (a few seconds on any machine; `$SECONDS` is not POSIX and
    /// `/bin/sh` is often dash) and the kernel delivers SIGKILL if the test
    /// process dies first, so a panic, an interrupted harness or a sandbox
    /// that denies `kill()` can never leave a runaway `sh` behind.
    ///
    /// The child prints `ready` once the trap is installed and this function
    /// waits for it, so the caller's SIGTERM cannot race ahead of the trap
    /// (which would silently test the polite path instead of the escalation).
    fn spawn_stubborn_child() -> ReapOnDrop {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap '' TERM; echo ready; i=0; while [ \"$i\" -lt 5000000 ]; do i=$((i + 1)); done",
            ])
            .stdout(Stdio::piped());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `prctl` is async-signal-safe and only touches the
            // forked child's own process state before `exec`.
            unsafe {
                command.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = ReapOnDrop(command.spawn().expect("spawn stubborn child"));
        let mut stdout = child.0.stdout.take().expect("piped stdout");
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(&mut stdout, &mut ready).expect("child readiness");
        assert_eq!(&ready, b"ready\n");
        child
    }

    #[test]
    fn terminate_secondary_bar_child_reaps_forced_exit() {
        let mut child = spawn_stubborn_child();

        let status = terminate_secondary_bar_child(&mut child.0, Duration::from_millis(20))
            .expect("terminate and reap child");

        assert!(!status.success());
        // The child must have been forced out, not have exited on its own:
        // that proves the SIGTERM -> SIGKILL escalation actually ran.
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        assert_eq!(
            child.0.try_wait().expect("query cached status"),
            Some(status)
        );
    }

    /// Regression: the bar is spawned from the event thread, whose SIGCHLD
    /// stays blocked for the run loop's signalfd, and std hands that mask to
    /// the child. The bar command unblocks it and changes nothing else: the
    /// bar stays in JWM's session.
    #[test]
    fn the_bar_starts_with_sigchld_unblocked_and_in_jwms_session() {
        use crate::external_command::test_support::{SigchldBlockedOnThisThread, SigchldProbe};

        let _blocked = SigchldBlockedOnThisThread::new();
        let probe = SigchldProbe::new("bar");
        // The bar's one argument is its ring-buffer path; `sh` runs it as a
        // script instead.
        let script = probe.script_file();
        let mut command =
            secondary_bar_command("/bin/sh", script.to_str().expect("a UTF-8 path"), 7);
        let mut child = ReapOnDrop(command.spawn().expect("spawn the probe bar"));

        assert!(child.0.wait().expect("reap the probe bar").success());
        assert!(!probe.child_blocked_sigchld());
        assert_eq!(probe.child_session(), unsafe { libc::getsid(0) });
    }

    #[test]
    fn terminate_secondary_bar_child_accepts_already_reaped_child() {
        let mut child = Command::new("/bin/true").spawn().expect("spawn child");
        let original = child.wait().expect("reap child");

        let status = terminate_secondary_bar_child(&mut child, Duration::ZERO)
            .expect("return cached status");

        assert_eq!(status, original);
    }
}
