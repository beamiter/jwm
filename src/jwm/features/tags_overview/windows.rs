//! Inspect one workspace without switching to it. Keep the grid and search
//! underneath, including the exact window chosen with Ctrl+Tab. The same
//! switcher cards render this page on all compositors.
use super::{Backend, CONFIG, ClientKey, Jwm, MonitorKey, TagsOverviewState, commit_mask};
use crate::backend::{
    api::{
        ScrollWindow, SwitcherCard, SwitcherCards, SystemUiButton, SystemUiButtonState,
        SystemUiHitTarget,
    },
    common_define::{Mods, keys},
    compositor_common::switcher_cards,
};
use crate::jwm::features::{launcher, switcher, system_ui::OverlayParts};

#[derive(Clone, Debug)]
pub(super) struct WorkspaceWindows {
    target: (MonitorKey, usize),
    // Native IDs can be reused. A closed client leaves a disabled slot until
    // the user returns to the grid, never a newly opened replacement.
    entries: Vec<ClientKey>,
    selected: usize,
    capacity: usize,
    pressed: Option<Press>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Card(usize, ClientKey),
    Back,
}

impl WorkspaceWindows {
    fn page(&self) -> std::ops::Range<usize> {
        let first = self.selected / self.capacity * self.capacity;
        first..(first + self.capacity).min(self.entries.len())
    }

    fn step(&mut self, delta: isize) {
        let len = self.entries.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }
}

impl TagsOverviewState {
    pub(crate) fn browsing_windows(&self) -> bool {
        self.windows.is_some()
    }
}

impl Jwm {
    pub(crate) fn browsing_workspace_windows(&self) -> bool {
        self.features
            .system_ui
            .tags_overview()
            .is_some_and(TagsOverviewState::browsing_windows)
    }

    fn workspace_windows_mut(&mut self) -> Option<&mut WorkspaceWindows> {
        self.features
            .system_ui
            .tags_overview_mut()?
            .windows
            .as_deref_mut()
    }

    fn workspace_member(&self, grid: &TagsOverviewState, index: usize, key: ClientKey) -> bool {
        let Some(&(monitor, tag)) = grid.targets.get(index) else {
            return false;
        };
        let config = CONFIG.load();
        let Some(mask) = commit_mask(tag, config.tags_length()) else {
            return false;
        };
        self.state.clients.get(key).is_some_and(|c| {
            self.state.sel_mon.is_some()
                && self.state.monitors.contains_key(monitor)
                && c.mon == Some(monitor)
                && c.state.tags & mask != 0
                && c.state.tags & config.tagmask() != config.tagmask()
                && !c.state.is_sticky
                && !c.state.is_swallowed
                && !c.state.is_dock
                && !c.state.is_desktop
                && !self.monitor_key_is_locked(monitor)
                && grid.client_keys.get(&c.win.raw()) == Some(&key)
                && self.wintoclient(c.win) == Some(key)
        })
    }

    fn workspace_card_eligible(&self, grid: &TagsOverviewState, key: ClientKey) -> bool {
        self.workspace_member(grid, grid.selected, key)
            && (grid.workspace_query().is_none_or(|q| q.trim().is_empty())
                || grid.matches_in_cell().contains(&key))
    }

    pub(crate) fn inspect_workspace(
        &mut self,
        backend: &mut dyn Backend,
        pointer: Option<(f64, f64)>,
    ) {
        let Some(grid) = self.features.system_ui.tags_overview() else {
            return;
        };
        if grid.pending.is_some() {
            return;
        }
        if grid.browsing_windows() {
            if let Some(overview) = self.features.system_ui.tags_overview_mut() {
                overview.windows = None;
            }
            backend.compositor_set_system_ui_hover(None);
            self.reset_system_ui_buttons(backend);
            self.sync_system_ui(backend);
            return;
        }
        let index = match pointer {
            Some((x, y)) => self.tags_overview_cell_at(x, y),
            None => grid.highlight(),
        };
        let Some(index) = index else { return };
        let Some(&target) = grid.targets.get(index) else {
            return;
        };
        let Some(stack) = self.state.monitor_stack.get(target.0) else {
            return;
        };
        // Right-clicking an empty or unmatched cell should not change the
        // search, selection or focus.
        let candidates: &[ClientKey] =
            if grid.workspace_query().is_some_and(|q| !q.trim().is_empty()) {
                grid.window_matches.get(index).map_or(&[], Vec::as_slice)
            } else {
                stack.as_slice()
            };
        let entries: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|&key| self.workspace_member(grid, index, key))
            .collect();
        if entries.is_empty() {
            return;
        }
        let Some(selection) = self.features.system_ui.tags_overview_mut() else {
            return;
        };
        selection.select_cell(index);
        let selected = selection
            .window_choice()
            .and_then(|(key, _)| entries.iter().position(|&k| k == key))
            .unwrap_or(0);
        selection.windows = Some(Box::new(WorkspaceWindows {
            target,
            entries,
            selected,
            capacity: 1,
            pressed: None,
        }));
        self.sync_system_ui(backend);
    }

    pub(crate) fn workspace_cards(
        &mut self,
        parts: &mut OverlayParts,
        width: f32,
    ) -> Option<SwitcherCards> {
        let windows = self.workspace_windows_mut()?;
        let capacity = switcher_cards::capacity(width);
        if windows.capacity != capacity {
            windows.capacity = capacity;
            windows.pressed = None;
        }
        let grid = self.features.system_ui.tags_overview()?;
        let windows = grid.windows.as_ref()?;
        let page = windows.page();
        let (monitor, tag) = windows.target;
        let mut title = format!("Workspace {}", tag + 1);
        if let Some(output) = grid.cells[grid.selected].output_number {
            title.push_str(&format!("  ·  Display {}", output + 1));
        }
        if grid.workspace_query().is_some_and(|q| !q.trim().is_empty()) {
            title.push_str("  ·  Matches");
        }
        parts.title = title.clone();
        parts.query = None;
        parts.hint = "Enter  focus    Tab  next    Esc  back".into();
        parts.items.clear();
        parts.selected = Some(windows.selected - page.start);
        parts.scroll = Some(ScrollWindow {
            first: page.start,
            visible: page.len(),
            total: windows.entries.len(),
        });
        let mut icons = Vec::new();
        let mut cards = Vec::new();
        for &key in &windows.entries[page] {
            let card = if self.workspace_card_eligible(grid, key) {
                let c = &self.state.clients[key];
                let application = switcher::card_application_label(&c.class, &c.instance);
                let name = switcher::card_title(&c.name);
                let active = self.state.monitors[monitor].get_active_tags();
                let visible = c.state.tags & active != 0;
                icons.push(if visible {
                    launcher::resolve_window_icon(&c.class, &c.instance)
                } else {
                    None
                });
                SwitcherCard {
                    // Inactive workspaces use a monogram, never the pixels
                    // of a surface parked outside the current view.
                    window: visible.then_some(c.win),
                    title: if name.is_empty() {
                        application.clone()
                    } else {
                        name
                    },
                    application: if application.is_empty() {
                        "Window".into()
                    } else {
                        application
                    },
                    minimized: c.state.is_hidden,
                    ordinal: 1,
                    count: 1,
                    ..Default::default()
                }
            } else {
                icons.push(None);
                SwitcherCard {
                    title: "Unavailable window".into(),
                    ..Default::default()
                }
            };
            parts.items.push(card.title.clone());
            cards.push(card);
        }
        parts.icons = icons.iter().any(Option::is_some).then_some(icons);
        Some(SwitcherCards {
            cards,
            workspace: Some(title),
            // Reuse the header scope button to get back to all workspaces.
            app_filter: width >= 480.,
            release: "Enter".into(),
            ..Default::default()
        })
    }

    fn workspace_card_at(&self, backend: &dyn Backend) -> Option<Press> {
        let grid = self.features.system_ui.tags_overview()?;
        let windows = grid.windows.as_ref()?;
        let (x, y) = self.last_mouse_root;
        let row = match backend.compositor_system_ui_hit_test(x, y) {
            SystemUiHitTarget::SwitcherApp => return Some(Press::Back),
            SystemUiHitTarget::Item(row, _) => row,
            _ => return None,
        };
        let index = windows.page().nth(row)?;
        let key = windows.entries[index];
        self.workspace_card_eligible(grid, key)
            .then_some(Press::Card(index, key))
    }

    pub(crate) fn hover_workspace_cards(&self, backend: &mut dyn Backend) {
        let Some(w) = self
            .features
            .system_ui
            .tags_overview()
            .and_then(|g| g.windows.as_ref())
        else {
            return;
        };
        let hit = self.workspace_card_at(backend);
        let button = SystemUiButton::SwitcherApp;
        backend.compositor_set_system_ui_buttons(SystemUiButtonState {
            hovered: (hit == Some(Press::Back)).then_some(button),
            pressed: (w.pressed == Some(Press::Back)).then_some(button),
        });
        backend.compositor_set_system_ui_hover(match hit {
            Some(Press::Card(index, _)) => Some(index - w.page().start),
            _ => None,
        });
    }

    fn activate_workspace_card(
        &mut self,
        backend: &mut dyn Backend,
        index: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dirty = self.system_ui_dirty;
        self.refresh_tags_overview();
        if !dirty
            && let Some(grid) = self.features.system_ui.tags_overview()
            && let Some(windows) = &grid.windows
            && let Some(&key) = windows.entries.get(index)
            && self.workspace_card_eligible(grid, key)
            && let Some(mask) = commit_mask(windows.target.1, CONFIG.load().tags_length())
        {
            let monitor = windows.target.0;
            if self.reveal_client(backend, key, Some(mask))? {
                self.close_system_ui(backend);
                self.broadcast_monitor_bar_ipc(backend, monitor);
                return Ok(());
            }
        }
        self.sync_system_ui(backend);
        Ok(())
    }

    pub(crate) fn workspace_cards_key(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
        repeat: bool,
        digit: Option<usize>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(w) = self.workspace_windows_mut() else {
            return Ok(());
        };
        if w.pressed.is_some() {
            if key == keys::KEY_Escape {
                w.pressed = None;
                self.reset_system_ui_buttons(backend);
            }
            return Ok(());
        }
        match key {
            keys::KEY_Escape | keys::KEY_F2 if !repeat => self.inspect_workspace(backend, None),
            keys::KEY_Return | keys::KEY_KP_Enter
                if !repeat && (mods - Mods::CONTROL).is_empty() =>
            {
                let index = w.selected;
                self.activate_workspace_card(backend, index)?;
            }
            _ if !repeat && mods.is_empty() && digit.is_some() => {
                if let Some(index) = digit.and_then(|i| w.page().nth(i)) {
                    self.activate_workspace_card(backend, index)?;
                }
            }
            _ => {
                match key {
                    keys::KEY_Left | keys::KEY_Up | keys::KEY_ISO_Left_Tab => w.step(-1),
                    keys::KEY_Tab if mods.contains(Mods::SHIFT) => w.step(-1),
                    keys::KEY_Right | keys::KEY_Down | keys::KEY_Tab => w.step(1),
                    keys::KEY_Home => w.selected = 0,
                    keys::KEY_End => w.selected = w.entries.len() - 1,
                    keys::KEY_Page_Down => {
                        w.selected = (w.selected + w.capacity).min(w.entries.len() - 1)
                    }
                    keys::KEY_Page_Up => w.selected = w.selected.saturating_sub(w.capacity),
                    _ => return Ok(()),
                }
                backend.compositor_set_system_ui_hover(None);
                self.reset_system_ui_buttons(backend);
                self.sync_system_ui(backend);
            }
        }
        Ok(())
    }

    pub(crate) fn workspace_cards_pointer(
        &mut self,
        backend: &mut dyn Backend,
        button: u8,
        release: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(windows) = self.workspace_windows_mut() else {
            return Ok(());
        };
        if release {
            if button == 1
                && let Some(target) = windows.pressed.take()
            {
                self.reset_system_ui_buttons(backend);
                if self.workspace_card_at(backend) == Some(target) {
                    match target {
                        Press::Back => self.inspect_workspace(backend, None),
                        Press::Card(index, _) => self.activate_workspace_card(backend, index)?,
                    }
                }
            }
            return Ok(());
        }
        if windows.pressed.is_some() {
            if button == 3 {
                windows.pressed = None;
                self.reset_system_ui_buttons(backend);
            }
            return Ok(());
        }
        match button {
            1 => {
                if let Some(target) = self.workspace_card_at(backend)
                    && !self.system_ui_dirty
                    && let Some(w) = self.workspace_windows_mut()
                {
                    w.pressed = Some(target);
                    if let Press::Card(index, _) = target {
                        w.selected = index;
                        self.sync_system_ui(backend);
                    }
                    self.hover_workspace_cards(backend);
                }
            }
            3 => self.inspect_workspace(backend, None),
            4..=7 => {
                windows.step(if matches!(button, 4 | 6) { -1 } else { 1 });
                self.sync_system_ui(backend);
            }
            _ => {}
        }
        Ok(())
    }
}
