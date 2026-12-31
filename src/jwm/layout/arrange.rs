// Top-level layout dispatch functions

use crate::backend::api::Backend;
use crate::core::layout::LayoutEnum;
use crate::core::models::{ClientKey, MonitorKey};
use crate::jwm::Jwm;
use log::{debug, warn};

impl Jwm {
    pub(crate) fn arrangemon(&mut self, backend: &mut dyn Backend, mon_key: MonitorKey) {
        self.arrangemon_for(backend, mon_key, None);
    }

    fn arrangemon_for(
        &mut self,
        backend: &mut dyn Backend,
        mon_key: MonitorKey,
        reveal: Option<ClientKey>,
    ) {
        if self.restart_adoption_in_progress() {
            return;
        }
        debug!("[arrangemon]");

        let Some(monitor) = self.state.monitors.get_mut(mon_key) else {
            warn!("Monitor {:?} not found", mon_key);
            return;
        };
        let layout_type = monitor.lt.clone();
        monitor.lt_symbol.clear();
        monitor.lt_symbol.push_str(layout_type.symbol());
        debug!("ltsymbol: {:?}", monitor.lt_symbol);

        // Empty layouts return before prepare_layout_resize can synchronize
        // topology. Retire only an existing current-scope override here, or a
        // last tile moved away and back could resurrect its stale intention.
        if *layout_type != LayoutEnum::FLOAT
            && let Some(scope) = self.layout_resize_scope(mon_key)
            && self
                .state
                .monitors
                .get(mon_key)
                .is_some_and(|monitor| monitor.layout_resizes.contains_key(&scope))
            && self.nexttiled(mon_key, None).is_none()
            && let Some(monitor) = self.state.monitors.get_mut(mon_key)
        {
            monitor.layout_resizes.remove(&scope);
        }

        match *layout_type {
            LayoutEnum::TILE => self.tile(backend, mon_key),
            LayoutEnum::MONOCLE => self.monocle(backend, mon_key),
            LayoutEnum::FIBONACCI => self.fibonacci(backend, mon_key),
            LayoutEnum::CENTERED_MASTER => self.centered_master(backend, mon_key),
            LayoutEnum::BSTACK => self.bstack(backend, mon_key),
            LayoutEnum::GRID => self.grid(backend, mon_key),
            LayoutEnum::DECK => self.deck(backend, mon_key),
            LayoutEnum::THREE_COL => self.three_col(backend, mon_key),
            LayoutEnum::TATAMI => self.tatami(backend, mon_key),
            LayoutEnum::FULLSCREEN => self.fullscreen_layout(backend, mon_key),
            LayoutEnum::SCROLLING => self.scrolling(backend, mon_key, reveal),
            LayoutEnum::VSTACK => self.vstack(backend, mon_key),
            LayoutEnum::FLOAT | _ => {}
        }
    }

    pub(crate) fn arrange(&mut self, backend: &mut dyn Backend, m_target: Option<MonitorKey>) {
        // A marker, not a diagnostic: this runs on every map, unmap, tag
        // switch and focus cycle, and the release default filter is `info`.
        // Keep it out of the session log.
        debug!("[arrange]");

        if let Some(monitor) = m_target {
            self.arrange_monitors(backend, &[monitor]);
        } else {
            let monitors = self.state.monitor_order.clone();
            self.arrange_monitors(backend, &monitors);
        }
    }

    pub(crate) fn arrange_monitors(&mut self, backend: &mut dyn Backend, monitors: &[MonitorKey]) {
        self.arrange_monitors_for(backend, monitors, None);
    }

    /// A restore has to place the target in the viewport before the backend
    /// can verify its geometry. The actual focus is committed only afterwards.
    pub(in crate::jwm) fn arrange_monitors_for(
        &mut self,
        backend: &mut dyn Backend,
        monitors: &[MonitorKey],
        reveal: Option<ClientKey>,
    ) {
        if self.restart_adoption_in_progress() {
            return;
        }

        for &mon_key in monitors {
            self.showhide_monitor(backend, mon_key);
        }

        // show_bar is per-tag but the bar window is not: switching to a tag
        // that hides it (the fullscreen layout, a toggled-off bar, or a
        // client that went fullscreen with F11) has to physically move the
        // bar, not just stop reserving its pixels.
        for &mon_key in monitors {
            self.sync_secondary_bar_position(backend, mon_key);
        }

        for &mon_key in monitors {
            self.arrangemon_for(backend, mon_key, reveal);
            // Every work-area change (strut, dock, layer shell, bar toggle,
            // tab bar, output resize) and every fullscreen/PiP exit ends in
            // an arrange, so this is where realized maximized windows are
            // re-fitted to the current work area. Idempotent: a window
            // already at its target is not touched.
            self.refit_maximized_clients(backend, mon_key);
            let _ = self.restack(backend, Some(mon_key));
        }
        let _ = backend.window_ops().flush();

        // Window moves the arrange just made are the overview's content:
        // rebuild the open grid's cells so it never shows stale wireframes.
        self.refresh_tags_overview();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn arrange_markers_stay_below_the_default_log_level() {
        // `arrange` runs per window event and `arrangemon` per monitor of
        // it; a bare marker at `info` is a write(2) into the journal for
        // each. The needle is assembled at runtime so it cannot match here.
        const SOURCE: &str = include_str!("arrange.rs");
        let body = SOURCE
            .split_once("fn arrangemon")
            .expect("arrangemon")
            .1
            .split_once("#[cfg(test)]")
            .expect("the test module")
            .0;
        let needle = format!("{}!(", "info");
        assert!(
            !body.contains(&needle),
            "arrange/arrangemon regained an info-level marker line"
        );
    }
}
