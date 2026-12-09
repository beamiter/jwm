//! Wildcard/glob selection dialog (Ctrl+M) for selecting, adding, or deselecting items by pattern.
use crate::{Shared, browser_chrome, copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::display_native_name;

const TITLE: &str = "JWM Files · 按通配符选择";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectMode {
    Replace,
    Add,
    Remove,
}

/// Match a single glob pattern supporting `*` (0+ chars) and `?` (1 char).
pub(crate) fn glob_match(pattern: &str, text: &str, case_sensitive: bool) -> bool {
    let p_owned: String;
    let t_owned: String;
    let (p_str, t_str) = if case_sensitive {
        (pattern, text)
    } else {
        p_owned = pattern.to_lowercase();
        t_owned = text.to_lowercase();
        (p_owned.as_str(), t_owned.as_str())
    };
    let p: Vec<char> = p_str.chars().collect();
    let t: Vec<char> = t_str.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Supports comma/semicolon-separated wildcard patterns, e.g. `*.png, *.jpg`.
pub(crate) fn matches_patterns(input: &str, name: &str, case_sensitive: bool) -> bool {
    let mut any_pattern = false;
    for part in input.split([',', ';']) {
        let pat = part.trim();
        if pat.is_empty() {
            continue;
        }
        any_pattern = true;
        if glob_match(pat, name, case_sensitive) {
            return true;
        }
    }
    if !any_pattern {
        return false;
    }
    false
}

fn count_matches(
    state: &Shared,
    selection: &gtk::MultiSelection,
    pattern: &str,
    case_sensitive: bool,
) -> (usize, usize) {
    let browser = state.borrow();
    let model_ok = selection
        .model()
        .and_downcast::<FileRowModel>()
        .is_some_and(|m| m.represents(&browser.entries));
    if !model_ok {
        return (0, 0);
    }
    let total = browser.entries.len();
    let matched = browser
        .entries
        .iter()
        .filter(|e| matches_patterns(pattern, &display_native_name(&e.name), case_sensitive))
        .count();
    (matched, total)
}

fn apply_pattern(
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    pattern: &str,
    case_sensitive: bool,
    mode: SelectMode,
) {
    let indices: Vec<u32> = {
        let browser = state.borrow();
        let model_ok = selection
            .model()
            .and_downcast::<FileRowModel>()
            .is_some_and(|m| m.represents(&browser.entries));
        if !model_ok {
            return;
        }
        browser
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                matches_patterns(pattern, &display_native_name(&e.name), case_sensitive)
            })
            .filter_map(|(i, _)| u32::try_from(i).ok())
            .collect()
    };
    let n = selection.n_items();
    let matched_bits = gtk::Bitset::new_empty();
    for &i in &indices {
        if i < n {
            matched_bits.add(i);
        }
    }
    let full = gtk::Bitset::new_range(0, n);
    match mode {
        SelectMode::Replace => {
            selection.set_selection(&matched_bits, &full);
            copy_ui::notice(status, &format!("已按通配符选中 {} 项。", indices.len()));
        }
        SelectMode::Add => {
            let next = selection.selection().copy();
            next.union(&matched_bits);
            selection.set_selection(&next, &full);
            copy_ui::notice(status, &format!("已追加选中 {} 项。", indices.len()));
        }
        SelectMode::Remove => {
            let next = selection.selection().copy();
            next.subtract(&matched_bits);
            selection.set_selection(&next, &full);
            copy_ui::notice(status, &format!("已取消选中 {} 项。", indices.len()));
        }
    }
}

fn show(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) -> gtk::Window {
    let dialog = gtk::Window::builder()
        .title(TITLE)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(480)
        .resizable(false)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.set_widget_name("jwm-files-select-pattern-dialog");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_margin_top(14);
    root.set_margin_bottom(14);

    let entry = gtk::Entry::builder()
        .placeholder_text("输入通配符，如 *.png, *.jpg 或 test_??.rs")
        .hexpand(true)
        .build();
    entry.set_widget_name("jwm-files-select-pattern-entry");
    root.append(&entry);

    let presets = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, pat) in [
        ("图片", "*.png, *.jpg, *.jpeg, *.webp"),
        ("代码", "*.rs, *.py, *.ts, *.js"),
        ("文档", "*.md, *.pdf, *.txt, *.csv"),
        ("归档", "*.zip, *.tar*, *.gz, *.7z"),
        ("隐藏项", ".*"),
    ] {
        let btn = gtk::Button::with_label(label);
        btn.add_css_class("flat");
        btn.add_css_class("jwm-filter-chip");
        let e = entry.clone();
        btn.connect_clicked(move |_| {
            e.set_text(pat);
            e.set_position(-1);
        });
        presets.append(&btn);
    }
    root.append(&presets);

    let opts = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let mode_drop = gtk::DropDown::from_strings(&["替换当前选区", "追加到选区", "从选区移除"]);
    mode_drop.set_widget_name("jwm-files-select-pattern-mode");
    let case_check = gtk::CheckButton::with_label("区分大小写");
    case_check.set_widget_name("jwm-files-select-pattern-case");
    opts.append(&mode_drop);
    opts.append(&case_check);
    root.append(&opts);

    let match_info = gtk::Label::new(Some("输入通配符以预览匹配数量"));
    match_info.set_widget_name("jwm-files-select-pattern-count");
    match_info.add_css_class("dim-label");
    match_info.set_xalign(0.0);
    root.append(&match_info);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel_btn = gtk::Button::with_label("取消");
    let apply_btn = gtk::Button::with_label("应用选区");
    apply_btn.set_widget_name("jwm-files-select-pattern-apply");
    apply_btn.add_css_class("suggested-action");
    apply_btn.set_sensitive(false);
    actions.append(&cancel_btn);
    actions.append(&apply_btn);
    root.append(&actions);

    dialog.set_child(Some(&root));

    let refresh_count = {
        let (state, selection, entry, case_check, match_info, apply_btn) = (
            state.clone(),
            selection.clone(),
            entry.clone(),
            case_check.clone(),
            match_info.clone(),
            apply_btn.clone(),
        );
        move || {
            let pat = entry.text();
            if pat.trim().is_empty() {
                match_info.set_text("输入通配符以预览匹配数量");
                apply_btn.set_sensitive(false);
                return;
            }
            let (matched, total) =
                count_matches(&state, &selection, pat.as_str(), case_check.is_active());
            match_info.set_text(&format!("匹配 {matched} / {total} 项"));
            apply_btn.set_sensitive(true);
        }
    };

    entry.connect_changed({
        let refresh = refresh_count.clone();
        move |_| refresh()
    });
    case_check.connect_toggled({
        let refresh = refresh_count.clone();
        move |_| refresh()
    });

    let commit = {
        let (state, selection, status, entry, case_check, mode_drop, dialog) = (
            state.clone(),
            selection.clone(),
            status.clone(),
            entry.clone(),
            case_check.clone(),
            mode_drop.clone(),
            dialog.downgrade(),
        );
        move || {
            let pat = entry.text();
            if pat.trim().is_empty() {
                return;
            }
            let mode = match mode_drop.selected() {
                1 => SelectMode::Add,
                2 => SelectMode::Remove,
                _ => SelectMode::Replace,
            };
            apply_pattern(
                &state,
                &selection,
                &status,
                pat.as_str(),
                case_check.is_active(),
                mode,
            );
            if let Some(d) = dialog.upgrade() {
                d.close();
            }
        }
    };

    entry.connect_activate({
        let commit = commit.clone();
        move |_| commit()
    });
    apply_btn.connect_clicked({
        let commit = commit.clone();
        move |_| commit()
    });
    cancel_btn.connect_clicked({
        let dialog = dialog.downgrade();
        move |_| {
            if let Some(d) = dialog.upgrade() {
                d.close();
            }
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let dialog = dialog.downgrade();
        move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(d) = dialog.upgrade()
            {
                d.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);

    dialog.present();
    entry.grab_focus();
    dialog
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("select-by-pattern", None);
    let (weak_win, state, selection, status) = (
        window.downgrade(),
        state.clone(),
        selection.clone(),
        status.clone(),
    );
    let active = glib::WeakRef::<gtk::Window>::new();
    action.connect_activate(move |_, _| {
        if state.borrow().in_knowledge() || state.borrow().tabs.active().remote.is_some() {
            return;
        }
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        if let Some(win) = weak_win.upgrade() {
            let panel = show(&win, &state, &selection, &status);
            active.set(Some(&panel));
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.select-by-pattern", &["<Control>m"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_multi_pattern_matching_work_accurately() {
        assert!(glob_match("*.png", "Photo.PNG", false));
        assert!(!glob_match("*.png", "Photo.PNG", true));
        assert!(glob_match("test_??.rs", "test_01.rs", true));
        assert!(!glob_match("test_??.rs", "test_1.rs", true));
        assert!(matches_patterns("*.png, *.rs", "main.rs", false));
        assert!(matches_patterns("*.png; *.rs", "pic.png", false));
        assert!(!matches_patterns("*.png, *.rs", "notes.txt", false));
        assert!(!matches_patterns("   ", "notes.txt", false));
    }
}
