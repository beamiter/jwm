//! Keep every workspace in its original position. The query belongs to the
//! open overview and only counts and application labels reach the cells.
use super::{Backend, CONFIG, ClientKey, Jwm, MonitorKey, TagsOverviewState, commit_mask};
use crate::backend::common_define::{Mods, keys};
use crate::jwm::features::{switcher, system_ui, window_query};

#[derive(Clone, Debug)]
pub(super) struct Search {
    query: String,
    origin: Option<(MonitorKey, usize)>,
    explicit: bool,
    // Only an explicit cycle may reveal a title. Keep both identities so a
    // multi-tag client cannot carry its preview onto a different workspace.
    choice: Option<((MonitorKey, usize), ClientKey)>,
}

impl TagsOverviewState {
    pub(crate) fn workspace_query(&self) -> Option<&str> {
        self.search.as_ref().map(|search| search.query.as_str())
    }

    pub(in crate::jwm::features) fn workspace_heading(&self) -> String {
        if self.workspace_query().is_none_or(|q| q.trim().is_empty()) {
            return "Workspaces".into();
        }
        let count = self
            .cells
            .iter()
            .filter(|cell| cell.summary.matches.is_some_and(|n| n > 0))
            .count();
        match count {
            1 => "1 workspace".into(),
            n => format!("{n} workspaces"),
        }
    }

    pub(super) fn matches_search(&self, index: usize) -> bool {
        self.search.is_none()
            || self
                .cells
                .get(index)
                .is_some_and(|cell| cell.summary.matches != Some(0))
    }

    pub(super) fn highlight(&self) -> Option<usize> {
        self.matches_search(self.selected).then_some(self.selected)
    }

    pub(in crate::jwm::features) fn has_workspace_match(&self) -> bool {
        self.workspace_match().is_some()
    }

    pub(super) fn matches_in_cell(&self) -> &[ClientKey] {
        self.window_matches
            .get(self.selected)
            .map_or(&[], Vec::as_slice)
    }

    pub(in crate::jwm::features) fn multiple_workspace_matches(&self) -> bool {
        self.matches_in_cell().len() > 1
    }

    pub(super) fn clear_window_choice(&mut self) {
        if let Some(search) = &mut self.search {
            search.choice = None;
        }
    }

    pub(super) fn window_choice(&self) -> Option<(ClientKey, usize)> {
        let (target, key) = self.search.as_ref()?.choice?;
        if self.targets.get(self.selected) != Some(&target) {
            return None;
        }
        let index = self
            .matches_in_cell()
            .iter()
            .position(|&entry| entry == key)?;
        Some((key, index))
    }

    fn workspace_match(&self) -> Option<ClientKey> {
        self.search.as_ref()?;
        self.window_choice()
            .map(|(key, _)| key)
            .or_else(|| self.matches_in_cell().first().copied())
    }

    fn restore_selection(&mut self, search: &Search) {
        if let Some(target) = search.origin
            && let Some(index) = self.targets.iter().position(|t| *t == target)
        {
            self.selected = index;
            self.selection_explicit = search.explicit;
        } else {
            self.selection_explicit = false;
        }
    }
}

impl Jwm {
    /// An activation or title change can invalidate the highlighted workspace
    /// before the next frame. A replacement match needs a fresh confirmation.
    pub(super) fn workspace_search_ready(&mut self, backend: &mut dyn Backend) -> bool {
        let Some(grid) = self.features.system_ui.tags_overview() else {
            return false;
        };
        if grid.search.is_none() {
            return true;
        }
        if grid.pending.is_some() || !grid.has_workspace_match() {
            return false;
        }
        let target = grid.targets.get(grid.selected).copied();
        let pending_update = self.system_ui_dirty;
        self.refresh_tags_overview();
        if !pending_update
            && target.is_some()
            && self
                .features
                .system_ui
                .tags_overview()
                .is_some_and(|current| {
                    current.has_workspace_match()
                        && current.targets.get(current.selected).copied() == target
                })
        {
            return true;
        }
        self.sync_system_ui(backend);
        false
    }

    /// Browse in stack order without moving focus or restoring any client.
    pub(crate) fn cycle_workspace_window(&mut self, backend: &mut dyn Backend, backwards: bool) {
        let Some(grid) = self.features.system_ui.tags_overview() else {
            return;
        };
        if !grid.multiple_workspace_matches() || grid.pending.is_some() {
            return;
        }
        let before = grid.workspace_match();
        if !self.workspace_search_ready(backend) {
            return;
        }
        if let Some(grid) = self.features.system_ui.tags_overview_mut()
            && grid.multiple_workspace_matches()
            && grid.workspace_match() == before
            && let Some(&target) = grid.targets.get(grid.selected)
        {
            let count = grid.matches_in_cell().len();
            let index = grid.window_choice().map_or(0, |(_, index)| index);
            let next = (index + if backwards { count - 1 } else { 1 }) % count;
            let key = grid.matches_in_cell()[next];
            if let Some(search) = &mut grid.search {
                search.choice = Some((target, key));
                grid.selection_explicit = true;
            }
        }
        self.sync_system_ui(backend);
    }

    /// Titles stay out of the cell labels and normal search results. Only
    /// the explicitly chosen window is named in the single-line caption.
    pub(crate) fn workspace_window_caption(&self) -> Option<String> {
        let grid = self.features.system_ui.tags_overview()?;
        let (key, index) = grid.window_choice()?;
        let client = self.state.clients.get(key)?;
        let (monitor, tag) = *grid.targets.get(grid.selected)?;
        if client.mon != Some(monitor)
            || self.monitor_key_is_locked(monitor)
            || client.state.tags & commit_mask(tag, CONFIG.load().tags_length())? == 0
            || client.state.is_dock
            || client.state.is_desktop
            || client.state.is_swallowed
            || client.state.is_sticky
        {
            return None;
        }
        let title = switcher::card_title(&client.name);
        // Two profiles may have identical titles and classes. Prefer their
        // instance words in the caption while the cell keeps its app label.
        let app = switcher::card_application_label(&client.instance, &client.class);
        let mut caption = format!("Window {} of {}", index + 1, grid.matches_in_cell().len());
        if client.state.is_hidden {
            caption.push_str("  ·  Minimized");
        }
        if !title.is_empty() {
            caption.push_str("  ·  ");
            caption.push_str(&title);
        }
        if !app.is_empty() && !app.eq_ignore_ascii_case(&title) {
            caption.push_str("  ·  ");
            caption.push_str(&app);
        }
        Some(caption)
    }

    /// Ctrl+Enter follows the chosen window or the first match by default.
    /// A new match on the *same* workspace also needs a fresh confirmation.
    pub(crate) fn focus_workspace_match(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(key) = self
            .features
            .system_ui
            .tags_overview()
            .and_then(TagsOverviewState::workspace_match)
        else {
            return Ok(());
        };
        if self.state.sel_mon.is_none() || !self.workspace_search_ready(backend) {
            return Ok(());
        }
        let Some(grid) = self.features.system_ui.tags_overview() else {
            return Ok(());
        };
        if grid.workspace_match() != Some(key) {
            self.sync_system_ui(backend);
            return Ok(());
        }
        let Some(&(monitor, tag)) = grid.targets.get(grid.selected) else {
            return Ok(());
        };
        let Some(mask) = commit_mask(tag, CONFIG.load().tags_length()) else {
            return Ok(());
        };
        if self.reveal_client(backend, key, Some(mask))? {
            self.close_system_ui(backend);
            self.broadcast_monitor_bar_ipc(backend, monitor);
        }
        Ok(())
    }

    /// Recheck only clients belonging to the unlocked snapshot. Minimized
    /// windows are searchable even though there is no outline to hit.
    pub(super) fn refresh_workspace_search(&self, grid: &mut TagsOverviewState, search: &Search) {
        grid.search = Some(search.clone());
        let query = search.query.trim();
        if query.is_empty() {
            return;
        }
        let config = CONFIG.load();
        let mask = config.tagmask();
        let query = crate::jwm::features::search_terms::lowercase_key(query);
        let filter = window_query::LiveFilter::parse(&query);
        let focused_tags = self.focused_workspace_mask(mask);
        grid.window_matches = vec![Vec::new(); grid.cells.len()];
        for (((monitor, _), cells), matches) in grid
            .output_geometry
            .iter()
            .zip(grid.cells.chunks_mut(config.tags_length()))
            .zip(grid.window_matches.chunks_mut(config.tags_length()))
        {
            for cell in cells.iter_mut() {
                cell.summary.matches = Some(0);
            }
            let Some(stack) = self.state.monitor_stack.get(*monitor) else {
                continue;
            };
            let Some(owner) = self.state.monitors.get(*monitor) else {
                continue;
            };
            let active = owner.get_active_tags();
            let focused = if self.state.sel_mon == Some(*monitor) {
                focused_tags
            } else {
                0
            };
            let current = filter.workspace_mask(active, true, focused);
            let other = filter.workspace_mask(active, false, focused);
            for &key in stack {
                let Some(client) = self.state.clients.get(key) else {
                    continue;
                };
                let tags = client.state.tags & mask;
                let workspace_mask = if tags & active != 0 { current } else { other };
                if tags == 0
                    || tags & workspace_mask == 0
                    || tags == mask
                    || client.state.is_sticky
                    || client.state.is_swallowed
                    || client.mon != Some(*monitor)
                    || grid.client_keys.get(&client.win.raw()) != Some(&key)
                    || !filter.matches_client(self, key, client)
                {
                    continue;
                }
                for (cell, keys) in cells
                    .iter_mut()
                    .zip(matches.iter_mut())
                    .filter(|(cell, _)| tags & workspace_mask & (1 << cell.tag_index) != 0)
                {
                    let summary = &mut cell.summary;
                    if keys.is_empty() {
                        let app = switcher::card_application_label(&client.class, &client.instance);
                        summary.application = (!app.is_empty()).then(|| app.into());
                    }
                    keys.push(key);
                    summary.matches = Some(keys.len());
                }
            }
        }
        if !grid.matches_search(grid.selected)
            && let Some(index) = (0..grid.cells.len()).find(|&i| grid.matches_search(i))
        {
            grid.select_cell(index);
        }
        if grid.window_choice().is_none() {
            grid.clear_window_choice();
        }
    }

    pub(super) fn leave_workspace_search(&mut self, backend: &mut dyn Backend) -> bool {
        let Some(grid) = self.features.system_ui.tags_overview_mut() else {
            return false;
        };
        let Some(search) = grid.search.take() else {
            return false;
        };
        grid.restore_selection(&search);
        self.refresh_tags_overview();
        self.sync_system_ui(backend);
        true
    }

    pub(crate) fn edit_workspace_search(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
    ) -> bool {
        let Some(grid) = self.features.system_ui.tags_overview_mut() else {
            return false;
        };
        if grid.pending.is_some() {
            return false;
        }
        let activate = (key == keys::KEY_f && mods == Mods::CONTROL)
            || (key == keys::KEY_slash && mods.is_empty() && grid.search.is_none());
        let erase = grid.search.is_some()
            && ((key == keys::KEY_BackSpace && mods.is_empty())
                || (mods == Mods::CONTROL
                    && matches!(key, keys::KEY_BackSpace | keys::KEY_w | keys::KEY_u)));
        let mut insert = None;
        if !activate && !erase {
            if mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER) {
                return false;
            }
            let Some(ch) = Self::system_ui_char(key, mods) else {
                return false;
            };
            if grid.search.is_none() && (ch.is_whitespace() || ch.is_ascii_digit()) {
                return false;
            }
            insert = Some(ch);
        }
        let search = grid.search.get_or_insert_with(|| Search {
            query: String::new(),
            origin: grid.targets.get(grid.selected).copied(),
            explicit: grid.selection_explicit,
            choice: None,
        });
        if erase {
            if search.query.is_empty() {
                return true;
            } else if key == keys::KEY_u {
                search.query.clear();
            } else if mods.contains(Mods::CONTROL) {
                system_ui::delete_last_query_word(&mut search.query);
            } else {
                system_ui::pop_shell_query(&mut search.query);
            }
        } else if let Some(ch) = insert
            && !system_ui::push_shell_query(&mut search.query, ch)
        {
            return true;
        }
        if erase || insert.is_some() {
            search.choice = None;
        }
        if erase && search.query.trim().is_empty() {
            let original = search.clone();
            grid.restore_selection(&original);
        }
        grid.transferred = None;
        self.refresh_tags_overview();
        self.sync_system_ui(backend);
        true
    }
}
