//! Mode-specific command routing. An action can switch to Knowledge when
//! invoked by name even though its keyboard binding is local to that view.
use super::{Shared, StaticCommand, gtk};
use gtk::prelude::*;
use jwm_content_core::commands::shortcut_label;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Scope {
    Local,
    Remote,
    Knowledge,
}

impl Scope {
    pub(super) fn current(state: &Shared) -> Self {
        let browser = state.borrow();
        if browser.in_knowledge() {
            Self::Knowledge
        } else if browser.tabs.active().remote.is_some() {
            Self::Remote
        } else {
            Self::Local
        }
    }

    pub(super) fn supports(self, action: &str) -> bool {
        if action.starts_with("win.knowledge-") {
            return true;
        }
        match action {
            "win.knowledge" => self != Self::Knowledge,
            "win.files-mode" => self == Self::Knowledge,
            "win.show-shortcuts"
            | "win.new-window"
            | "win.operation-history"
            | "win.copy-journal"
            | "win.batch-copy-result"
            | "win.recent-content" => true,
            _ if self == Self::Knowledge => false,
            "win.space-analyzer"
            | "win.find-duplicates"
            | "win.toggle-inspector"
            | "win.toggle-pane-focus"
            | "win.select-same-kind"
            | "win.restore-selection"
            | "win.copy-item-name"
            | "win.copy-terminal-arguments"
            | "win.open-folder-in-tab"
            | "win.folder-terminal"
            | "win.new-symlink"
            | "win.batch-rename"
            | "win.bookmark-current-folder"
            | "win.search-subdirectories"
            | "win.duplicate-file"
            | "win.move-to-home-trash"
            | "win.open-with"
            | "win.new-file"
            | "win.cut-file" => self == Self::Local,
            _ => true,
        }
    }

    pub(super) fn shortcut(
        self,
        command: &StaticCommand,
        app: &gtk::Application,
    ) -> Option<String> {
        // The Knowledge view's controller takes precedence over window
        // accelerators (e.g. Ctrl+F, Alt+D and F9).
        if command.action.starts_with("win.knowledge-") {
            return command
                .shortcut
                .filter(|_| self == Self::Knowledge)
                .map(str::to_owned);
        }
        let action = match command.action {
            "win.files-mode" | "win.knowledge" => "win.toggle-knowledge",
            name => name,
        };
        let bound = app.accels_for_action(action);
        let Some(accel) = bound.first() else {
            // Key controllers do not register GtkApplication accelerators.
            return command.shortcut.map(str::to_owned);
        };
        let (key, mods) = gtk::accelerator_parse(accel)?;
        Some(shortcut_label(&gtk::accelerator_get_label(key, mods)))
    }
}
