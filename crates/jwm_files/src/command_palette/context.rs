//! Mode-specific command routing. An action can switch to Knowledge when
//! invoked by name even though its keyboard binding is local to that view.
use super::{Shared, StaticCommand, gtk};
use gtk::prelude::*;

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
        Some(chord(&gtk::accelerator_get_label(key, mods)))
    }
}

/// GTK can print Shift+Ctrl+I while the shortcuts view uses Ctrl+Shift+I.
/// Accept either spelling, keep the key itself (including a literal '+'),
/// and leave the underlying application accelerators untouched.
pub(super) fn chord(text: &str) -> String {
    let mut keys = [false; 6];
    let mut rest = text.trim();
    while let Some((prefix, tail)) = rest.split_once('+') {
        let index = match prefix.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "primary" => 0,
            "shift" => 1,
            "alt" => 2,
            "super" => 3,
            "meta" => 4,
            "hyper" => 5,
            _ => break,
        };
        keys[index] = true;
        rest = tail.trim();
    }
    let mut result = String::new();
    for (enabled, label) in keys
        .into_iter()
        .zip(["Ctrl+", "Shift+", "Alt+", "Super+", "Meta+", "Hyper+"])
    {
        if enabled {
            result.push_str(label);
        }
    }
    result.push_str(if rest.eq_ignore_ascii_case("return") {
        "Enter"
    } else {
        rest
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shortcut_aliases_do_not_change_target_keys() {
        assert_eq!(chord("Shift+Ctrl+I"), "Ctrl+Shift+I");
        assert_eq!(chord(" Control + Shift + Return "), "Ctrl+Shift+Enter");
        assert_eq!(chord("Ctrl++"), "Ctrl++");
        assert_eq!(chord("C++"), "C++");
    }
}
