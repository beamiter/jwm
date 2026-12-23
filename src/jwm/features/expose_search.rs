//! Search filters the opening Exposé snapshot without admitting new clients.
use super::expose_plan;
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
}

fn matches(query: &str, name: &str, class: &str, instance: &str) -> bool {
    let haystack = format!("{name} {class} {instance}").to_lowercase();
    query
        .split_whitespace()
        .all(|word| haystack.contains(&word.to_lowercase()))
}

impl Jwm {
    pub(crate) fn expose_search_total(&self) -> usize {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .map_or(0, |s| s.windows.len())
    }
    pub(crate) fn expose_search_has_query(&self) -> bool {
        self.features
            .expose_client_keys
            .search
            .as_ref()
            .is_some_and(|s| !s.query.is_empty())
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
        backend.compositor_set_expose_search(grid.search.as_ref().map(|search| ExposeSearch {
            query: search.query.clone(),
            editing: search.editing,
            matches: grid.order.len(),
            total: search.windows.len(),
        }));
    }

    /// Rebuild from generation-checked opening identities, preserving their order.
    pub(crate) fn refresh_expose_search(&mut self, backend: &mut dyn Backend) {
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
        let windows =
            expose_plan::grid_windows(search.windows.iter().filter_map(|&(window, key)| {
                let client = &self.state.clients[key];
                matches(&search.query, &client.name, &client.class, &client.instance)
                    .then(|| self.expose_candidate(key))
                    .filter(|candidate| candidate.0 == window)
            }));
        let preferred = if search.query.is_empty() {
            search.origin.or(current)
        } else {
            current
        };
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
        if !search.editing && search.query.is_empty() {
            search.origin = backend.compositor_expose_selected();
        }
        if key == keys::KEY_Escape {
            if search.query.is_empty() {
                return false;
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
                while search.query.ends_with(char::is_whitespace) {
                    search.query.pop();
                }
                while search
                    .query
                    .chars()
                    .last()
                    .is_some_and(|ch| !ch.is_whitespace())
                {
                    search.query.pop();
                }
            } else {
                search.query.pop();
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

#[cfg(test)]
mod tests {
    use super::matches;
    #[test]
    fn search_words_match_title_application_and_instance_without_case() {
        assert!(matches(
            "release notebook",
            "Release Checklist",
            "org.jwm.Notebook",
            "editor"
        ));
        assert!(matches("ÉTÉ", "Notes été", "Editor", ""));
        assert!(matches("work", "", "", "Workspace"));
        assert!(!matches(
            "release browser",
            "Release Checklist",
            "Notebook",
            "editor"
        ));
        assert!(matches("  ", "", "", ""));
    }
}
