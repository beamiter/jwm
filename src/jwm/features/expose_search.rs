//! Search filters the opening Exposé snapshot without admitting new clients.
use super::{
    expose_compare::{Comparison, Step},
    expose_plan, switcher,
};
use crate::backend::{
    api::{Backend, ExposeSearch},
    common_define::{Mods, WindowId, keys},
};
use crate::core::models::ClientKey;
use crate::jwm::Jwm;

#[derive(Clone, Debug, Default)]
pub(crate) struct Search {
    pub(super) query: String,
    pub(super) editing: bool,
    pub(super) windows: Vec<(WindowId, ClientKey)>,
    pub(super) origin: Option<WindowId>,
    pub(super) application: Option<Application>,
    pub(super) comparison: Option<Comparison>,
    pub(super) refresh_pending: bool,
}

/// Zooming in suspends the original search. It never copies the opening
/// client list, so returning cannot revive a retired or replaced window.
#[derive(Clone, Debug)]
pub(super) struct Application {
    identity: String,
    label: String,
    total: usize,
    query: String,
    editing: bool,
    origin: Option<WindowId>,
    selected: WindowId,
}

impl Search {
    fn leave_application(&mut self) -> Option<WindowId> {
        let app = self.application.take()?;
        self.query = app.query;
        self.editing = app.editing;
        self.origin = app.origin;
        Some(app.selected)
    }
}

impl Jwm {
    pub(crate) fn expose_search_total(&self) -> usize {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .map_or(0, |s| s.windows.len())
    }
    pub(crate) fn expose_search_filtered(&self) -> bool {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .is_some_and(|s| !s.query.is_empty() || s.application.is_some())
    }

    pub(crate) fn expose_search_has_windows(&self) -> bool {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .is_some_and(|s| !s.windows.is_empty())
    }
    pub(crate) fn publish_expose_search(&self, backend: &mut dyn Backend) {
        let grid = &self.features.expose_client_keys;
        backend.compositor_set_expose_search(grid.search.as_ref().map(|search| {
            ExposeSearch {
                query: search.query.clone(),
                editing: search.editing,
                matches: grid.order.len(),
                total: search
                    .application
                    .as_ref()
                    .map_or(search.windows.len(), |app| app.total),
                application: search.application.as_ref().map(|app| app.label.clone()),
                application_shortcut: self.expose_application_shortcut(),
                comparison: search.comparison.map(|pair| (pair.position, pair.total)),
                compare_shortcut: self.expose_compare_shortcut(),
            }
        }));
    }

    pub(crate) fn toggle_expose_application(
        &mut self,
        backend: &mut dyn Backend,
        target: Option<WindowId>,
    ) {
        let target = target.and_then(|win| self.live_expose_client(win).map(|key| (win, key)));
        let grid = &mut self.features.expose_client_keys;
        if grid.transfer.is_some() || grid.decision.is_some() {
            return;
        }
        let Some(search) = &mut grid.search else {
            return;
        };
        if search.comparison.is_some() {
            return;
        }
        if let Some(previous) = search.leave_application() {
            self.refresh_expose_selection(backend, Some(previous), Step::Keep);
            return;
        }
        let Some((window, key)) = target else {
            return;
        };
        let client = &self.state.clients[key];
        let label = switcher::card_application_label(&client.class, &client.instance);
        search.application = Some(Application {
            identity: switcher::card_application(&client.class, &client.instance, window.raw()),
            label: if label.is_empty() {
                "This window".into()
            } else {
                label
            },
            total: 0,
            query: std::mem::take(&mut search.query),
            editing: search.editing,
            origin: search.origin.replace(window),
            selected: window,
        });
        self.refresh_expose_selection(backend, Some(window), Step::Keep);
    }

    /// The client may withdraw without a close request from the grid. A
    /// configure unmap or the destroy following an earlier unmap is harmless.
    pub(crate) fn expose_window_withdrawn(&mut self, window: WindowId) {
        let Some(search) = &mut self.features.expose_client_keys.search else {
            return;
        };
        let live = self.state.win_to_client.get(&window);
        search.refresh_pending |= (search.application.is_some() || search.comparison.is_some())
            && search
                .windows
                .iter()
                .any(|(id, key)| *id == window && live != Some(key));
    }

    /// A fixed-size hint can add or remove an opening client from the
    /// current search. Keep every held decision's hit targets until it ends.
    /// Call only after the client's fixed-size state actually changed.
    pub(crate) fn expose_window_size_hints_changed(&mut self, key: ClientKey) {
        let Some(search) = &mut self.features.expose_client_keys.search else {
            return;
        };
        if search.refresh_pending
            || search.query.is_empty()
            || !search.windows.iter().any(|&(window, opening)| {
                opening == key && self.state.win_to_client.get(&window) == Some(&key)
            })
        {
            return;
        }
        let query = super::search_terms::lowercase_key(&search.query);
        search.refresh_pending =
            super::window_query::LiveFilter::parse(&query).depends_on_fixed_size();
    }

    /// Rebuilding the grid resets its gesture state. Wait for the original
    /// drag, click or key-up decision to settle before changing hit targets.
    pub(crate) fn flush_expose_application(&mut self, backend: &mut dyn Backend) {
        let grid = &self.features.expose_client_keys;
        if grid.transfer.is_some()
            || grid.decision.is_some()
            || !grid.search.as_ref().is_some_and(|s| s.refresh_pending)
        {
            return;
        }
        let selected = backend.compositor_expose_selected();
        self.refresh_expose_selection(backend, selected, Step::Keep);
        if !self.expose_search_has_windows()
            && let Err(error) = self.apply_expose_action(backend, expose_plan::plan_escape())
        {
            log::error!("Could not exit empty Exposé: {error}");
        }
    }

    /// Rebuild from generation-checked opening identities, preserving their order.
    pub(crate) fn refresh_expose_search(&mut self, backend: &mut dyn Backend) {
        self.refresh_expose_selection(backend, None, Step::Keep);
    }

    /// A live client can change its title or application between painting a
    /// result and releasing Enter or the pointer. Recheck the single action
    /// target, outside grid traversal and pointer motion. If it left the
    /// search, show the new results and consume this action without applying
    /// it to a replacement.
    pub(crate) fn expose_search_accepts_action(
        &mut self,
        backend: &mut dyn Backend,
        key: ClientKey,
    ) -> bool {
        let Some(search) = &self.features.expose_client_keys.search else {
            return true;
        };
        let Some(client) = self.state.clients.get(key) else {
            return false;
        };
        if search.application.as_ref().is_some_and(|app| {
            switcher::card_application(&client.class, &client.instance, client.win.raw())
                != app.identity
        }) || (!search.query.is_empty()
            && !super::window_query::LiveFilter::parse(&super::search_terms::lowercase_key(
                &search.query,
            ))
            .matches_client(self, key, client))
        {
            self.refresh_expose_search(backend);
            return false;
        }
        true
    }

    pub(super) fn refresh_expose_selection(
        &mut self,
        backend: &mut dyn Backend,
        mut preferred: Option<WindowId>,
        step: Step,
    ) {
        let Some(mut search) = self.features.expose_client_keys.search.take() else {
            return;
        };
        let current = backend.compositor_expose_selected();
        search.windows.retain(|&(window, key)| {
            self.wintoclient(window) == Some(key)
                && self.overview_window_visible(key)
                && self
                    .state
                    .clients
                    .get(key)
                    .is_some_and(|c| c.geometry.w > 0 && c.geometry.h > 0)
        });
        search.refresh_pending = false;
        let mut members = Vec::new();
        if let Some(app) = &mut search.application {
            members.extend(search.windows.iter().copied().filter(|&(window, key)| {
                let client = &self.state.clients[key];
                switcher::card_application(&client.class, &client.instance, window.raw())
                    == app.identity
            }));
            app.total = members.len();
            if members.is_empty() {
                preferred = search.leave_application();
            }
        }
        let population = if search.application.is_some() {
            &members
        } else {
            &search.windows
        };
        let query = super::search_terms::lowercase_key(&search.query);
        let filter = super::window_query::LiveFilter::parse(&query);
        let mut candidates: Vec<_> = population
            .iter()
            .filter_map(|&(window, key)| {
                let client = &self.state.clients[key];
                filter
                    .matches_client(self, key, client)
                    .then(|| self.expose_candidate(key))
                    .filter(|candidate| candidate.0 == window)
            })
            .collect();
        if let Some(pair) = &mut search.comparison {
            if let Some(other) = pair.project(&mut candidates, step) {
                preferred = preferred.or(Some(other));
            } else {
                preferred = Some(pair.anchor());
                search.comparison = None;
            }
        }
        let windows = expose_plan::grid_windows(candidates);
        let preferred = preferred.or(if search.query.is_empty() {
            search.origin.or(current)
        } else {
            current
        });
        let selected = preferred
            .filter(|id| windows.iter().any(|w| w.0 == *id))
            .or_else(|| windows.first().map(|w| w.0));
        self.features.expose_client_keys.search = Some(search);
        self.remember_expose_grid(backend, windows.iter().map(|w| w.0));
        backend.compositor_set_expose_mode(true, windows);
        backend.compositor_expose_select(selected);
    }

    /// A close request retires its identity immediately, even if a client delays exit.
    pub(crate) fn retire_expose_search_window(&mut self, window: WindowId) {
        if let Some(search) = &mut self.features.expose_client_keys.search {
            search.windows.retain(|&(id, _)| id != window);
            if let Some(app) = &mut search.application {
                app.total = app.total.saturating_sub(1);
            }
        }
    }

    pub(crate) fn edit_expose_search(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
    ) -> bool {
        let grid = &mut self.features.expose_client_keys;
        if grid.transfer.is_some() {
            return false;
        }
        let Some(search) = &mut grid.search else {
            return false;
        };
        if search.comparison.is_some() {
            return false;
        }
        if !search.editing && search.query.is_empty() {
            search.origin = backend.compositor_expose_selected();
        }
        if key == keys::KEY_Escape {
            if search.query.is_empty() {
                if search.application.is_none() {
                    return false;
                }
                self.toggle_expose_application(backend, None);
                return true;
            }
            search.query.clear();
            search.editing = false;
        } else if (key == keys::KEY_f
            && mods & (Mods::CONTROL | Mods::ALT | Mods::SUPER) == Mods::CONTROL)
            || (key == keys::KEY_slash
                && !mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                && !search.editing
                && search.query.is_empty())
        {
            search.editing = true;
        } else if key == keys::KEY_BackSpace && search.editing {
            // Editing an empty field must never fall through to the legacy
            // close shortcut, even on a second physical press.
            if search.query.is_empty() || mods.intersects(Mods::ALT | Mods::SUPER) {
                return true;
            }
            if mods.contains(Mods::CONTROL) {
                super::system_ui::delete_last_query_word(&mut search.query);
            } else {
                super::system_ui::pop_shell_query(&mut search.query);
            }
        } else {
            if mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                || (key == keys::KEY_m && search.query.is_empty() && !search.editing)
            {
                return false;
            }
            let Some(ch) = Self::system_ui_char(key, mods) else {
                return false;
            };
            if !search.editing && ch.is_whitespace() {
                return true;
            }
            search.editing = true;
            if search.query.chars().count() < 128 {
                search.query.push(ch);
            }
        }
        self.refresh_expose_search(backend);
        true
    }

    pub(crate) fn defer_expose_key(
        &mut self,
        backend: &mut dyn Backend,
        code: u8,
        key: u32,
        repeat: bool,
    ) -> bool {
        if self.features.expose_client_keys.decision.is_some() {
            return true;
        }
        if !backend.key_ops().modal_key_release_needs_grab() {
            return false;
        }
        let action = match key {
            keys::KEY_Escape => expose_plan::plan_escape(),
            keys::KEY_Return | keys::KEY_KP_Enter => {
                let selected = backend.compositor_expose_selected();
                if selected.is_none() {
                    return true;
                }
                expose_plan::plan_click(selected)
            }
            _ => return false,
        };
        if !repeat {
            self.features.expose_client_keys.decision = Some((code, action));
        }
        true
    }

    pub(crate) fn release_expose_key(&mut self, backend: &mut dyn Backend, code: u8) -> bool {
        let Some((held, _)) = self.features.expose_client_keys.decision.as_ref() else {
            return false;
        };
        if *held == code {
            let (_, action) = self.features.expose_client_keys.decision.take().unwrap();
            if let Err(error) = self.apply_expose_action(backend, action) {
                log::error!("Expose confirmation failed: {error}");
            }
        }
        true
    }
}
