//! The guide describes configured bindings without ever dispatching them.
use super::super::search_terms::{self, lowercase_key};
use super::SystemUiState;
use crate::backend::api::{ShortcutRow, ShortcutScope};
use crate::backend::compositor_common::system_ui_panel::ShortcutLayout;
use crate::jwm::features::launcher::fuzzy_score;
use std::cmp::Reverse;

pub(super) const NO_MATCH: &str = "No matching shortcuts";

impl ShortcutScope {
    // Decide before generating a display name. For example, a custom
    // launcher named "layout" is still an app and its leader keys may vary.
    pub(crate) fn for_binding(function: &str) -> Self {
        match function {
            "app_launcher" | "spawn" | "music_player" | "video_player" | "eva_toggle"
            | "eva_wake_toggle" | "calendar" | "clipboard_picker" | "wallpaper_picker" => {
                Self::Apps
            }
            "view"
            | "tag"
            | "toggleview"
            | "toggletag"
            | "tagmon"
            | "tagmon_to_tag"
            | "focusmon"
            | "focusmon_tag"
            | "focus_monitor_direction"
            | "send_monitor_direction"
            | "swapmon"
            | "swap_monitors"
            | "loopview"
            | "toggle_tags_overview" => Self::Workspaces,
            "setlayout"
            | "lastlayout"
            | "cyclelayout"
            | "layout_picker"
            | "setmfact"
            | "setgaps"
            | "setcfact"
            | "incnmaster"
            | "movestack"
            | "swap_direction"
            | "zoom"
            | "resize_horizontal"
            | "resize_vertical"
            | "reset_layout_size"
            | "toggle_spawn_placement" => Self::Layouts,
            f if f.starts_with("scrolling_") => Self::Layouts,
            "focusstack"
            | "focus_direction"
            | "killclient"
            | "minimize"
            | "restore_preview"
            | "show_desktop"
            | "toggle_shortcut_passthrough"
            | "snap_window"
            | "restore_snap"
            | "togglefloating"
            | "window_switcher"
            | "application_switcher"
            | "movemouse"
            | "resizemouse"
            | "resizemouse_float"
            | "togglesticky"
            | "togglescratchpad"
            | "togglepip"
            | "togglemaximize"
            | "toggle_overview"
            | "cycle_overview"
            | "toggle_peek"
            | "toggle_expose" => Self::Windows,
            f if f.starts_with("snap_pair_") => Self::Windows,
            _ => Self::System,
        }
    }
}

impl SystemUiState {
    pub(crate) fn shortcut_scope(&self) -> Option<ShortcutScope> {
        match self {
            Self::Info { scope, .. } => *scope,
            _ => None,
        }
    }

    pub(crate) fn set_shortcut_scope(&mut self, next: ShortcutScope) -> bool {
        let Self::Info {
            scope: Some(scope), ..
        } = self
        else {
            return false;
        };
        if *scope == next {
            return false;
        }
        *scope = next;
        self.refresh_matches();
        true
    }

    pub(super) fn shortcut_empty_message(&self) -> String {
        match self.shortcut_scope() {
            Some(ShortcutScope::All) | None => NO_MATCH.into(),
            Some(scope) if self.has_search_query() => format!("No matches in {}", scope.label()),
            Some(ShortcutScope::Gestures) => "No swipes configured".into(),
            Some(scope) => format!("No shortcuts in {}", scope.label()),
        }
    }

    pub(crate) fn fit_shortcuts(&mut self, viewport: [f32; 2], font: f32) {
        let Self::Info {
            visible_rows,
            matches,
            offset,
            list_scroll,
            ..
        } = self
        else {
            return;
        };
        *visible_rows = ShortcutLayout::new(viewport, font).capacity;
        let last = matches.len().saturating_sub(*visible_rows);
        *offset = (*offset).min(last);
        if let Some(scroll) = list_scroll {
            *scroll = scroll.clamp(0., last as f64);
        }
    }

    pub(crate) fn shortcut_rows(&self) -> Vec<ShortcutRow> {
        let Self::Info { lines, matches, .. } = self else {
            return Vec::new();
        };
        if matches.is_empty() {
            return vec![ShortcutRow {
                keys: String::new(),
                action: self.shortcut_empty_message(),
                scope: self.shortcut_scope().unwrap_or(ShortcutScope::All),
            }];
        }
        let slice = self.pointer_list_slice().expect("shortcut window");
        matches
            .iter()
            .skip(slice.first)
            .take(slice.rendered)
            .map(|&i| lines[i].display())
            .collect()
    }
}

impl ShortcutRow {
    pub(crate) fn plain_text(&self) -> String {
        if self.keys.is_empty() {
            self.action.clone()
        } else {
            format!("{:<28} {}", self.keys, self.action)
        }
    }

    fn display(&self) -> Self {
        let mut keys = String::with_capacity(self.keys.len());
        for (step_index, step) in self.keys.split(" then ").enumerate() {
            if step_index != 0 {
                keys.push_str(" then ");
            }
            for (index, key) in step.split('+').enumerate() {
                if index != 0 {
                    keys.push('+');
                }
                push_key_name(&mut keys, key);
            }
        }
        let mut action = match self.action.as_str() {
            "eva_toggle" => "Toggle EVA".to_owned(),
            "eva_wake_toggle" => "Toggle EVA wake word".to_owned(),
            "wifi_picker" => "Wi-Fi networks".to_owned(),
            "bluetooth_picker" => "Bluetooth devices".to_owned(),
            "clipboard_picker" => "Clipboard history".to_owned(),
            "wallpaper_picker" => "Choose wallpaper".to_owned(),
            "app_launcher" => "App launcher".to_owned(),
            "togglebar" => "Toggle status bar".to_owned(),
            "togglefloating" => "Toggle floating window".to_owned(),
            "togglemaximize" => "Toggle maximized window".to_owned(),
            "togglepip" => "Toggle picture-in-picture".to_owned(),
            "togglesticky" => "Show window on all workspaces".to_owned(),
            "window_switcher" => "Switch windows".to_owned(),
            "application_switcher" => "Switch within an app".to_owned(),
            "window_switcher next" => "Switch windows forward".to_owned(),
            "window_switcher previous" => "Switch windows backward".to_owned(),
            "application_switcher next" => "Next window in this app".to_owned(),
            "application_switcher previous" => "Previous window in this app".to_owned(),
            "loopview previous" => "Previous workspace".to_owned(),
            "loopview next" => "Next workspace".to_owned(),
            "focusmon next" => "Focus next monitor".to_owned(),
            "focusmon previous" => "Focus previous monitor".to_owned(),
            "minimize" => "Minimize window".to_owned(),
            "killclient" => "Close window".to_owned(),
            "zoom" => "Promote window to master".to_owned(),
            "snap_window maximize" => "Maximize or restore window".to_owned(),
            "restore_snap" => "Restore snapped or maximized window".to_owned(),
            "focus_direction left" => "Focus window to the left".to_owned(),
            "focus_direction right" => "Focus window to the right".to_owned(),
            "focus_direction up" => "Focus window above".to_owned(),
            "focus_direction down" => "Focus window below".to_owned(),
            "swap_direction left" => "Swap with tile to the left".to_owned(),
            "swap_direction right" => "Swap with tile to the right".to_owned(),
            "swap_direction up" => "Swap with tile above".to_owned(),
            "swap_direction down" => "Swap with tile below".to_owned(),
            "focus_monitor_direction left" => "Focus monitor to the left".to_owned(),
            "focus_monitor_direction right" => "Focus monitor to the right".to_owned(),
            "focus_monitor_direction up" => "Focus monitor above".to_owned(),
            "focus_monitor_direction down" => "Focus monitor below".to_owned(),
            "send_monitor_direction left" => "Send window to monitor on the left".to_owned(),
            "send_monitor_direction right" => "Send window to monitor on the right".to_owned(),
            "send_monitor_direction up" => "Send window to monitor above".to_owned(),
            "send_monitor_direction down" => "Send window to monitor below".to_owned(),
            "loopview" => "Cycle workspaces".to_owned(),
            "setgaps" => "Adjust window gaps".to_owned(),
            "togglescratchpad" => "Toggle scratchpad".to_owned(),
            "togglecompositor" => "Toggle compositor".to_owned(),
            "togglepartialdamage" => "Toggle partial redraw".to_owned(),
            "setcfact" => "Adjust window size factor".to_owned(),
            "movestack" => "Reorder window".to_owned(),
            "focusmon" => "Focus monitor".to_owned(),
            "cyclelayout" => "Cycle layouts".to_owned(),
            "tagmon" => "Send to monitor".to_owned(),
            "toggle_expose" => "Window overview".to_owned(),
            "toggle_tags_overview" => "Workspace overview".to_owned(),
            "toggle_peek" => "Peek at desktop".to_owned(),
            "toggle_recording" => "Start or stop screen recording".to_owned(),
            "toggle_audio_recording" => "Start or stop audio recording".to_owned(),
            "show_keybindings" => "Keyboard shortcuts".to_owned(),
            s if s.starts_with("view tag ") && s.ends_with("on next monitor") => {
                s.replacen("tag", "workspace", 1)
            }
            s if s.starts_with("send to tag ") => s.replacen("tag", "workspace", 1),
            s if s.starts_with("view tag 1-") => "Switch to workspace".to_owned(),
            s if s.starts_with("move to tag 1-") => "Move window to workspace".to_owned(),
            s if s.starts_with("toggle view tag 1-") => "Toggle workspace visibility".to_owned(),
            s if s.starts_with("toggle tag 1-") => "Toggle window on workspace".to_owned(),
            s if s.starts_with("spawn ") => format!("Launch {}", &s[6..]),
            s if s.starts_with("layout: ") => s.to_owned(),
            s => s.replace('_', " "),
        };
        if let Some(first) = action.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let keys = match keys.split_once("f ") {
            Some((count, direction)) if count.parse::<u8>().is_ok() => {
                format!("{count}-finger swipe {direction}")
            }
            _ => keys,
        };
        Self {
            keys,
            action,
            scope: self.scope,
        }
    }
}

fn push_key_name(output: &mut String, key: &str) {
    if let [byte] = key.as_bytes() {
        output.push(char::from(byte.to_ascii_uppercase()));
        return;
    }
    if let Some(keypad) = key.strip_prefix("KP_") {
        let label = match keypad {
            "Prior" | "Page_Up" => "Page Up",
            "Next" | "Page_Down" => "Page Down",
            other => other,
        };
        output.push_str("Numpad ");
        output.push_str(label);
        return;
    }
    output.push_str(match key {
        "Mod1" => "Alt",
        "Control" => "Ctrl",
        "Mod4" | "Win" => "Super",
        "Escape" => "Esc",
        "Return" => "Enter",
        "slash" => "/",
        "grave" => "`",
        "comma" => ",",
        "period" => ".",
        "minus" => "-",
        "equal" => "=",
        "space" => "Space",
        "XF86AudioRaiseVolume" => "Volume up",
        "XF86AudioLowerVolume" => "Volume down",
        "XF86AudioMute" => "Mute",
        "XF86AudioMicMute" => "Mute mic",
        "XF86MonBrightnessUp" => "Brightness up",
        "XF86MonBrightnessDown" => "Brightness down",
        "XF86AudioPlay" => "Play / Pause",
        "XF86AudioPrev" => "Previous track",
        "XF86AudioNext" => "Next track",
        "XF86AudioStop" => "Stop",
        other => other,
    });
}

fn aliases(action: &str) -> &'static str {
    match action {
        "show_keybindings" => "快捷键 帮助",
        "control_center" => "控制中心 设置",
        "notification_center" => "通知中心",
        "app_launcher" => "启动器 搜索",
        "calendar" => "日历 日期",
        "clipboard_picker" => "剪贴板 历史",
        "loopview next" => "cycle workspaces 下一个工作区 切换桌面",
        "loopview previous" => "cycle workspaces 上一个工作区 切换桌面",
        "window_switcher next" => "下一个窗口 正向切换",
        "window_switcher previous" => "上一个窗口 反向切换",
        "application_switcher next" => "switch within an app 同一应用 下一个窗口",
        "application_switcher previous" => "switch within an app 同一应用 上一个窗口",
        "focusmon next" => "focus monitor 下一个显示器",
        "focusmon previous" => "focus monitor 上一个显示器",
        "restore_snap" => "unsnap unmaximize restore position size 取消吸附 还原窗口 恢复大小",
        "focus_direction left" => "focus left 向左聚焦窗口 左侧窗口",
        "focus_direction right" => "focus right 向右聚焦窗口 右侧窗口",
        "focus_direction up" => "focus up 向上聚焦窗口 上方窗口",
        "focus_direction down" => "focus down 向下聚焦窗口 下方窗口",
        "swap_direction left" => "swap left 向左交换平铺窗口",
        "swap_direction right" => "swap right 向右交换平铺窗口",
        "swap_direction up" => "swap up 向上交换平铺窗口",
        "swap_direction down" => "swap down 向下交换平铺窗口",
        "focus_monitor_direction left" => "focus screen left 切换到左侧显示器 左屏",
        "focus_monitor_direction right" => "focus screen right 切换到右侧显示器 右屏",
        "focus_monitor_direction up" => "focus screen up 切换到上方显示器 上屏",
        "focus_monitor_direction down" => "focus screen down 切换到下方显示器 下屏",
        "send_monitor_direction left" => "move screen left 移动窗口到左侧显示器 左屏",
        "send_monitor_direction right" => "move screen right 移动窗口到右侧显示器 右屏",
        "send_monitor_direction up" => "move screen up 移动窗口到上方显示器 上屏",
        "send_monitor_direction down" => "move screen down 移动窗口到下方显示器 下屏",
        "toggle_tags_overview" => "工作区 桌面 查找窗口 聚焦窗口 find window focus",
        "toggle_expose" => "窗口 总览",
        "wallpaper_picker" => "壁纸",
        "take_screenshot" | "take_screenshot_fullscreen" => "截图",
        "toggle_recording" | "adjust_recording_region" => "录屏",
        "toggle_audio_recording" => "录音",
        "volume_adjust" | "volume_mute" => "音量",
        "brightness_adjust" => "亮度",
        "lock_screen" => "锁屏",
        "bluetooth_picker" => "蓝牙",
        "wifi_picker" => "无线网络",
        _ => "",
    }
}

fn canonical(key: &str) -> &str {
    match key {
        "mod1" => "alt",
        "mod4" | "win" => "super",
        "control" => "ctrl",
        "lock" => "capslock",
        "return" => "enter",
        "escape" => "esc",
        "kp_prior" => "kp_page_up",
        "kp_next" => "kp_page_down",
        "slash" => "/",
        other => other,
    }
}

fn modifier(key: &str) -> bool {
    matches!(
        canonical(key),
        "alt" | "ctrl" | "shift" | "super" | "mod2" | "mod3" | "mod5" | "capslock"
    )
}

// A complete combination is an exact lookup. In particular Alt+R must not
// suggest Ctrl+Alt+R. Each half of a leader sequence is independently searchable.
fn combination(step: &str, query: &str, following: &[&str]) -> bool {
    if !query.contains('+') {
        return canonical(step) == canonical(query);
    }
    let Some((modifiers, key)) = step.rsplit_once('+') else {
        return false;
    };
    let Some((wanted, suffix)) = query.rsplit_once('+') else {
        return false;
    };
    let mut actual: smallvec::SmallVec<[&str; 4]> = modifiers.split('+').map(canonical).collect();
    for part in wanted.split('+') {
        let Some(index) = actual.iter().position(|&m| m == canonical(part)) else {
            return false;
        };
        actual.swap_remove(index);
    }
    if suffix.is_empty() {
        return true;
    }
    if actual.contains(&canonical(suffix)) {
        // A modifier-only search such as "ctrl+alt" is still being composed.
        return true;
    }
    if !actual.is_empty() {
        return false;
    }
    if let Some(last) = key.strip_prefix("[1-").and_then(|s| s.strip_suffix(']')) {
        return suffix == key || (suffix.len() == 1 && ("1"..=last).contains(&suffix));
    }
    // Quoted keycaps include the entire name. In a plain search the rest
    // of a multiword keycap such as "Volume up" comes from following words.
    if canonical(key) == canonical(suffix) {
        return true;
    }
    let mut name = key.split_whitespace();
    name.next()
        .is_some_and(|first| canonical(first) == canonical(suffix))
        && name
            .enumerate()
            .all(|(index, part)| following.get(index) == Some(&part))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Key,
    Action,
}

fn field(name: &str) -> Option<Field> {
    match name {
        "key" | "按键" | "快捷键" => Some(Field::Key),
        "action" | "动作" | "操作" => Some(Field::Action),
        _ => None,
    }
}

// Each step can use either its configured name or its displayed keycap.
// A bare key in a quoted sequence must still match a whole unmodified step.
fn sequence(keys: [&str; 2], first: &str, second: &str) -> bool {
    let steps = keys.map(|keys| keys.split_once(" then "));
    steps
        .iter()
        .flatten()
        .any(|(leader, _)| combination(leader, first, &[]))
        && steps
            .iter()
            .flatten()
            .any(|(_, next)| combination(next, second, &[]))
}

// Use the same exact chord rules for ranked words and mandatory filters.
// A failed combination must never fall back to a substring of a longer one.
fn binding(keys: [&str; 2], word: &str, following: &[&str]) -> Option<bool> {
    if word.contains('+') && !word.starts_with('+') {
        return Some(keys.iter().any(|keys| {
            keys.split(" then ")
                .any(|step| combination(step, word, following))
        }));
    }
    if modifier(word) || matches!(canonical(word), "kp_page_up" | "kp_page_down") {
        return Some(keys.iter().any(|keys| {
            keys.split(" then ")
                .flat_map(|step| step.split('+'))
                .any(|k| canonical(k) == canonical(word))
        }));
    }
    None
}

// Join spaced keycaps before the shared parser splits them into search
// terms. Keep quoted action text literal, including its choice of plus sign.
fn shortcut_query(input: &str) -> String {
    let input = lowercase_key(input);
    if !input.contains(['+', '＋']) {
        return input;
    }
    let mut result = String::with_capacity(input.len());
    let mut rest = input.as_str();
    let mut closing = None;
    let mut quoted_action = false;
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        if closing == Some(ch) {
            closing = None;
            quoted_action = false;
        } else if closing.is_none() && matches!(ch, '"' | '“') {
            closing = Some(if ch == '“' { '”' } else { '"' });
            quoted_action = result
                .strip_suffix([':', '：'])
                .and_then(|prefix| prefix.split_whitespace().next_back())
                .is_some_and(|name| {
                    field(name.trim_start_matches(['-', '－'])) == Some(Field::Action)
                });
        }
        if quoted_action || !matches!(ch, '+' | '＋') {
            result.push(ch);
            continue;
        }
        let left = result.trim_end();
        let part = left
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '+' | ':' | '：' | '"' | '“'))
            .next()
            .unwrap_or_default();
        if modifier(part.trim_start_matches(['-', '－'])) {
            // A trailing "Ctrl+" remains a modifier prefix before another
            // filter, exclusion or ordinary action word.
            let next = rest.split_whitespace().next().unwrap_or_default();
            let key = next.trim_end_matches(['"', '”']);
            // "Ctrl+ Alt+ V" has two spaces after separators. Inspect
            // only the first keycap of "Alt+" for the modifier check.
            let first = key.split(['+', '＋']).next().unwrap_or_default();
            let join = closing.is_some()
                || left.len() != result.len()
                || key.chars().count() == 1
                || modifier(first);
            result.truncate(left.len());
            if join
                && !next.starts_with(['"', '“'])
                && (!next.starts_with(['-', '－']) || key == "-")
                && !next
                    .split_once([':', '：'])
                    .is_some_and(|(name, _)| field(name).is_some())
            {
                rest = rest.trim_start();
            }
        }
        result.push('+');
    }
    result
}

pub(super) fn search_scoped(
    lines: &[ShortcutRow],
    query: &str,
    scope: Option<ShortcutScope>,
) -> Vec<usize> {
    let scope = scope.filter(|s| *s != ShortcutScope::All);
    let query = shortcut_query(query);
    let mut filters = Vec::new();
    let Some(ranked) = search_terms::ranked(&query, field, |term| {
        if term.field != Some(Field::Action)
            && (term.value.starts_with('+') || term.value.contains("++"))
        {
            return None;
        }
        filters.push(term);
        Some(())
    }) else {
        return Vec::new();
    };
    let words: Vec<_> = ranked.split_whitespace().collect();
    if words.is_empty() && filters.is_empty() {
        return match scope {
            None => (0..lines.len()).collect(),
            Some(group) => lines
                .iter()
                .enumerate()
                .filter_map(|(index, row)| (row.scope == group).then_some(index))
                .collect(),
        };
    }
    let mut scored: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            // Preserve original row indices and rank only the visible group.
            if scope.is_some_and(|group| line.scope != group) {
                return None;
            }
            let display = line.display();
            let keys = [lowercase_key(&line.keys), lowercase_key(&display.keys)];
            let keys = keys.each_ref().map(String::as_str);
            let actions = [lowercase_key(&line.action), lowercase_key(&display.action)];
            let actions = [
                actions[0].as_str(),
                actions[1].as_str(),
                aliases(&line.action),
            ];

            for term in &filters {
                let word = term.value;
                let action = || actions.iter().any(|s| s.contains(word));
                let found = if term.field == Some(Field::Action) {
                    action()
                } else if let Some((first, second)) = word.split_once(" then ") {
                    sequence(keys, first, second) || (term.field.is_none() && action())
                } else {
                    binding(keys, word, &[]).unwrap_or_else(|| {
                        keys.iter().any(|s| s.contains(word)) || (term.field.is_none() && action())
                    })
                };
                if found == term.excluded {
                    return None;
                }
            }
            // Compare the weakest term, avoiding overflow from the launcher's
            // very high scores for literal substrings.
            let mut score = usize::MAX;
            for (index, &word) in words.iter().enumerate() {
                if let Some(found) = binding(keys, word, &words[index + 1..]) {
                    if !found {
                        return None;
                    }
                } else {
                    let best = keys
                        .into_iter()
                        .chain(actions)
                        // Keep fuzzy single-term search. Each term of a compound
                        // query has to appear in at least one field.
                        .filter(|field| words.len() == 1 || field.contains(word))
                        .filter_map(|field| fuzzy_score(field, word))
                        .max()?;
                    score = score.min(best);
                }
            }
            Some((Reverse(score), i))
        })
        .collect();
    scored.sort_unstable();
    scored.into_iter().map(|(_, i)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(lines: &[ShortcutRow], query: &str) -> Vec<usize> {
        search_scoped(lines, query, None)
    }

    fn row(keys: &str, action: &str) -> ShortcutRow {
        ShortcutRow {
            keys: keys.to_string(),
            action: action.to_string(),
            scope: ShortcutScope::for_binding(action),
        }
    }

    #[test]
    fn monitor_direction_actions_are_searchable_in_workspaces() {
        let rows = [
            row("Mod4+Control+Left", "focus_monitor_direction left"),
            row("Mod4+Control+Shift+Right", "send_monitor_direction right"),
        ];
        for action in ["focus_monitor_direction", "send_monitor_direction"] {
            assert_eq!(
                ShortcutScope::for_binding(action),
                ShortcutScope::Workspaces
            );
        }
        assert_eq!(search(&rows, "切换到左侧显示器"), vec![0]);
        assert_eq!(search(&rows, "移动窗口到右侧显示器"), vec![1]);
        assert_eq!(
            rows[1].display().action,
            "Send window to monitor on the right"
        );
    }

    #[test]
    fn directional_swap_has_its_own_searchable_layout_action() {
        let rows = [
            row("Mod4+Left", "focus_direction left"),
            row("Mod4+Shift+Left", "swap_direction left"),
        ];
        assert_eq!(
            ShortcutScope::for_binding("swap_direction"),
            ShortcutScope::Layouts
        );
        assert_eq!(rows[1].display().action, "Swap with tile to the left");
        assert_eq!(search(&rows, "向左交换平铺窗口"), vec![1]);
        assert_eq!(search(&rows, "super+shift+left"), vec![1]);
    }

    #[test]
    fn directional_focus_shortcuts_are_searchable_by_direction_and_key() {
        let rows = [
            row("Mod4+Left", "focus_direction left"),
            row("Mod4+Up", "focus_direction up"),
        ];
        assert_eq!(
            ShortcutScope::for_binding("focus_direction"),
            ShortcutScope::Windows
        );
        assert_eq!(rows[0].display().action, "Focus window to the left");
        assert_eq!(search(&rows, "向上聚焦窗口"), vec![1]);
        assert_eq!(search(&rows, "Super+Left"), vec![0]);
    }

    #[test]
    fn modifier_order_and_key_aliases_match_without_extra_modifiers() {
        let rows = [
            row("Mod1+Control+v", "clipboard_picker"),
            row("Mod1+v", "app_launcher"),
            row("Mod4+Shift+Return", "spawn term"),
            row("Mod1+Shift+slash", "show_keybindings"),
            row("Mod1+[1-5]", "view tag 1-5"),
            row("Mod1+Control+[1-5]", "toggle view tag 1-5"),
            row("Mod4+x then Control+e", "calendar"),
        ];
        for (query, index) in [
            ("CTRL+alt+V", 0),
            ("Alt+v", 1),
            ("shift+win+enter", 2),
            ("alt+shift+/", 3),
            ("alt+5", 4),
            ("ctrl+alt+1", 5),
            ("ctrl+e", 6),
            ("mod4+x", 6),
        ] {
            assert_eq!(search(&rows, query), vec![index], "{query}");
        }
        for query in ["Alt+0", "Alt+6", "super+enter", "alt+alt+v", "Ctrl+V"] {
            assert!(search(&rows, query).is_empty(), "{query}");
        }
        assert_eq!(search(&rows, "ctrl+alt+"), vec![0, 5]);
        assert_eq!(search(&rows, "Ctrl + Alt"), vec![0, 5]);
        assert_eq!(search(&rows, "Ctrl + Alt + V"), vec![0]);
        assert_eq!(rows[6].display().keys, "Super+X then Ctrl+E");
        assert_eq!(
            rows[3].plain_text(),
            format!("{:<28} show_keybindings", "Mod1+Shift+slash")
        );
    }

    #[test]
    fn spaced_chords_keep_exact_modifiers_and_literal_action_filters() {
        let rows = [
            row("Control+v", "build + run"),
            row("Control+Shift+v", "build+run"),
            row("Control+XF86AudioRaiseVolume", "Ctrl　＋　V"),
            row("Mod4+x then Control+v", "editor"),
            row("Mod1+minus", "editor"),
        ];
        for query in [
            "Ctrl +V",
            "Ctrl+ V",
            "Ctrl   +    V",
            "按键：Control　＋　V",
            "快捷键：“Ctrl　＋V”",
        ] {
            assert_eq!(search(&rows, query), vec![0, 3], "{query}");
        }
        assert_eq!(search(&rows, "Shift　＋ Ctrl  +  V"), vec![1]);
        for query in [
            "Ctrl+ Shift+ V",
            "Ctrl+ Shift+V",
            "按键：Ctrl＋　Shift＋　V",
        ] {
            assert_eq!(search(&rows, query), vec![1], "{query}");
        }
        assert_eq!(search(&rows, "按键：“Ctrl＋　Volume up”"), vec![2]);
        assert_eq!(search(&rows, "按键：“Win ＋ X then Ctrl　＋　V”"), vec![3]);
        assert_eq!(search(&rows, "key:Alt + -"), vec![4]);
        assert_eq!(search(&rows, "key:ctrl+ -key:Ctrl  +  V"), vec![1, 2]);
        assert_eq!(search(&rows, "key:ctrl+ editor"), vec![3]);
        assert_eq!(search(&rows, r#"action:"build + run""#), vec![0]);
        assert_eq!(search(&rows, "操作：“Ctrl　＋　V”"), vec![2]);
        assert_eq!(search(&rows, "key:Ctrl + V －动作：“build + run”"), vec![3]);
        assert!(search(&rows, "动作：“Ctrl　＋　V").is_empty());
    }

    #[test]
    fn spaced_custom_modifiers_match_only_the_configured_chord() {
        let rows = [
            row("Mod5+q", "calendar"),
            row("Mod3+q", "show_keybindings"),
            row("Mod2+q", "Mod5 + Q"),
            row("Mod5+Control+q", "editor"),
            row("Lock+q", "leader"),
            row("CapsLock+e", "other leader"),
        ];
        for (query, index) in [
            ("Mod5 + Q", 0),
            ("按键：Mod3　＋　Q", 1),
            ("快捷键：“Mod2 + Q”", 2),
            ("key:Ctrl+ Mod5 + Q", 3),
            ("key:CapsLock + Q", 4),
            ("key:Lock　＋　E", 5),
            (r#"action:"Mod5 + Q""#, 2),
        ] {
            assert_eq!(search(&rows, query), vec![index], "{query}");
        }
        assert_eq!(search(&rows, "key:Mod5+ －按键：Mod5　＋　Q"), vec![3]);
        assert!(search(&rows, "key:AltGr + Q").is_empty());
    }

    #[test]
    fn keypad_names_and_page_aliases_keep_their_distinct_shortcuts() {
        let rows = [
            row("Control+KP_Left", "next"),
            row("Control+Left", "previous"),
            row("Control+KP_Prior", "up"),
            row("Control+KP_Page_Down", "down"),
            row("Control+KP_Enter", "apply"),
            row("Control+Return", "open"),
        ];
        assert_eq!(rows[0].display().keys, "Ctrl+Numpad Left");
        assert_eq!(rows[2].display().keys, "Ctrl+Numpad Page Up");
        assert_eq!(rows[2].keys, "Control+KP_Prior");
        for (query, index) in [
            ("Ctrl+Left", 1),
            ("ctrl+kp_left", 0),
            ("Ctrl+Numpad Left", 0),
            ("Ctrl+KP_Page_Up", 2),
            ("key:KP_Page_Up", 2),
            ("按键：“Ctrl＋Numpad Page Up”", 2),
            ("Ctrl+KP_Next", 3),
            ("key:KP_Next", 3),
            ("Ctrl+Numpad Enter", 4),
            ("Ctrl+Enter", 5),
        ] {
            assert_eq!(search(&rows, query), vec![index], "{query}");
        }
    }

    #[test]
    fn named_media_keys_match_the_entire_displayed_label_or_configured_symbol() {
        let rows = [
            row("Control+XF86AudioRaiseVolume", "togglebar"),
            row("Control+XF86AudioLowerVolume", "volume_adjust"),
            row("Mod4+Control+XF86AudioRaiseVolume", "volume_adjust"),
        ];
        for term in ["ctrl+volume up", "control+XF86AudioRaiseVolume"] {
            assert_eq!(search(&rows, term), vec![0]);
        }
        assert_eq!(search(&rows, "ctrl+volume down"), vec![1]);
        assert_eq!(search(&rows, "Ctrl+Win+Volume up"), vec![2]);
    }

    #[test]
    fn shortcut_queries_mix_actions_keys_and_words_in_any_order() {
        let rows = [
            row("Mod1+Control+r", "toggle_recording"),
            row("Control+Print", "toggle_recording"),
            row("Mod1+Control+v", "clipboard_picker"),
            row("3f left", "custom_swipe"),
        ];
        assert_eq!(search(&rows, "录屏 ctrl"), vec![0, 1]);
        assert_eq!(search(&rows, "record alt"), vec![0]);
        assert_eq!(search(&rows, "Ctrl+ Alt+ V"), vec![2]);
        assert_eq!(search(&rows, "剪贴板"), vec![2]);
        assert_eq!(search(&rows, "clipboard_picker"), vec![2]);
        assert_eq!(search(&rows, "custom left"), vec![3]);
        assert_eq!(search(&rows, "swipe 3"), vec![3]);
        assert_eq!(search(&rows, "   "), vec![0, 1, 2, 3]);
    }

    #[test]
    fn phrases_and_exclusions_use_one_field_and_keep_plain_word_ranking() {
        let rows = [
            row("Mod1+Control+r", "toggle_recording"),
            row("Control+r", "toggle_audio_recording"),
            row("3f left", "custom_swipe"),
            row("Control+e", "spawn cafe\u{301}"),
        ];
        assert_eq!(search(&rows, r#""stop screen" -audio"#), vec![0]);
        assert!(search(&rows, r#""stop recording""#).is_empty());
        assert!(search(&rows, r#""left custom""#).is_empty());
        assert_eq!(search(&rows, "录屏 －操作：录音"), vec![0]);
        assert_eq!(search(&rows, "操作：“stop audio” －按键：Alt"), vec![1]);
        assert_eq!(search(&rows, "key:ctrl -\"screen recording\""), vec![1, 3]);
        assert_eq!(search(&rows, "action:café"), vec![3]);
        assert_eq!(search(&rows, "scrrec key:ctrl"), vec![0]);
        assert!(search(&rows, "action:scrrec").is_empty());
        assert_eq!(search(&rows, "-scrrec"), vec![0, 1, 2, 3]);
        assert_eq!(search(&rows, "record -missing"), search(&rows, "record"));
    }

    #[test]
    fn field_filters_share_exact_chords_aliases_and_leader_order() {
        let rows = [
            row("Control+s", "spawn editor"),
            row("Control+Shift+s", "spawn editor"),
            row("Mod4+x then Control+s", "spawn editor"),
            row("Control+XF86AudioRaiseVolume", "volume_adjust"),
            row("Mod1+[1-5]", "view tag 1-5"),
            row("Mod1+minus", "spawn editor"),
            row("3f left", "loopview previous"),
        ];
        assert_eq!(search(&rows, "快捷键：Ctrl＋S 动作：editor"), vec![0, 2]);
        assert_eq!(search(&rows, "key:ctrl+ -\"Control+S\""), vec![1, 3]);
        assert_eq!(search(&rows, r#"key:"win+x then ctrl+s""#), vec![2]);
        assert!(search(&rows, r#""ctrl+s then super+x""#).is_empty());
        assert_eq!(search(&rows, "key:ctrl+s -key:super+x"), vec![0]);
        assert_eq!(search(&rows, "key:“Ctrl + Volume up”"), vec![3]);
        assert!(search(&rows, "key:“Ctrl+Volume up extra”").is_empty());
        assert_eq!(search(&rows, "key:Alt+5"), vec![4]);
        assert_eq!(search(&rows, "key:alt+-"), vec![5]);
        assert_eq!(search(&rows, "key:\"swipe left\" action:工作区"), vec![6]);
        assert!(search(&rows, "action:swipe").is_empty());
        assert!(search(&rows, "key:editor").is_empty());
    }

    #[test]
    fn quoted_sequences_match_whole_steps_in_order_with_independent_key_names() {
        let rows = [
            row("Mod4+x then Control+s", "spawn editor"),
            row("x then c", "spawn editor"),
            row("Mod4+x then c", "spawn editor"),
            row("Control+comma then Mod1+minus", "spawn editor"),
            row("Control+Shift+comma then Mod1+minus", "spawn editor"),
            row("Control+comma then Mod1+Shift+minus", "spawn editor"),
            row("Mod1+t", "spawn check then run"),
        ];
        assert_eq!(search(&rows, r#"key:"x then c""#), vec![1]);
        assert_eq!(search(&rows, r#""x then c""#), vec![1]);
        assert_eq!(search(&rows, r#"key:"win+x then c""#), vec![2]);
        assert_eq!(search(&rows, r#"key:"win+x then ctrl+s""#), vec![0]);
        assert!(search(&rows, r#"key:"x then ctrl+s""#).is_empty());
        assert!(search(&rows, r#"key:"win+x then s""#).is_empty());
        assert!(search(&rows, r#"key:"c then x""#).is_empty());
        assert_eq!(search(&rows, r#"key:"Ctrl+, then Alt+minus""#), vec![3]);
        assert_eq!(search(&rows, "按键：“Ctrl＋comma then Alt＋-”"), vec![3]);
        assert_eq!(
            search(&rows, r#"key:"shift+ctrl+, then mod1+minus""#),
            vec![4]
        );
        assert_eq!(search(&rows, r#"key:win -key:"x then c""#), vec![0, 2]);
        assert_eq!(search(&rows, r#"key:win -"super+x then c""#), vec![0]);
        assert_eq!(
            search(&rows, r#"key:comma -key:"ctrl+comma then alt+-""#),
            vec![4, 5]
        );
        assert_eq!(search(&rows, r#""check then run""#), vec![6]);
        assert!(search(&rows, r#"key:"check then run""#).is_empty());
    }

    #[test]
    fn unfinished_shortcut_filters_show_no_rows() {
        let rows = [row("Control+v", "clipboard_picker")];
        for query in [
            "clipboard -",
            "－",
            "key:",
            "-操作：",
            "action:\"\"",
            "key:\"ctrl+v",
            "剪贴板 －“历史",
            "-key:ctrl++x",
            "-key:+",
            "key:ctrl -key:control",
        ] {
            assert!(search(&rows, query).is_empty(), "{query}");
        }
    }

    #[test]
    fn workspace_search_is_discoverable_in_both_languages() {
        let rows = [row("Mod1+o", "toggle_tags_overview")];
        for query in ["find window", "工作区 聚焦窗口", "查找窗口"] {
            assert_eq!(search(&rows, query), vec![0]);
        }
    }

    #[test]
    fn swipe_labels_distinguish_directions_and_keep_the_original_search_terms() {
        use crate::config::{ArgumentConfig, ChordConfig, GestureSwipeConfig};
        let gestures = [("left", -1), ("right", 1)].map(|(direction, delta)| GestureSwipeConfig {
            fingers: 3,
            direction: direction.to_owned(),
            function: "loopview".to_owned(),
            argument: ArgumentConfig::Int(delta),
        });
        let rows =
            crate::jwm::keybinding_viewer_rows(&[], 9, &gestures, "Mod1", &ChordConfig::default());
        let mut guide = SystemUiState::shortcut_guide("Help", rows);
        guide.set_shortcut_scope(ShortcutScope::Gestures);
        let actions = guide.shortcut_rows();
        assert_eq!(actions[0].action, "Previous workspace");
        assert_eq!(actions[1].action, "Next workspace");
        for (query, n) in [
            ("cycle workspaces", 2),
            ("loopview", 2),
            ("下一个工作区", 1),
            ("key:swipe -action:下一个", 1),
            ("按键：“swipe left” －操作：下一个", 1),
        ] {
            guide.clear_search_query();
            for c in query.chars() {
                guide.push_char(c);
            }
            assert_eq!(guide.overlay_parts().scroll.unwrap().total, n);
        }
    }

    #[test]
    fn shortcut_scopes_keep_original_indices_and_global_score_order() {
        let mut rows = [
            row("Mod4+w", "window_switcher"),
            row("Mod4+Control+w", "wallpaper_picker"),
            row("Super+w", "show_desktop"),
            row("Mod4+e then Control+KP_Prior", "calendar"),
            row("3f left", "window_switcher"),
            row("Mod4+u", "window_switcher"),
        ];
        rows[4].scope = ShortcutScope::Gestures;
        for query in [
            "",
            "w",
            "Switch windows",
            "key:Super+w",
            "-key:ctrl",
            "key:\"super+e then ctrl+Numpad Page Up\"",
            "按键：",
        ] {
            let all = search(&rows, query);
            assert_eq!(search_scoped(&rows, query, Some(ShortcutScope::All)), all);
            for group in [
                ShortcutScope::Apps,
                ShortcutScope::Windows,
                ShortcutScope::Gestures,
                ShortcutScope::Layouts,
            ] {
                let expected: Vec<_> = all
                    .iter()
                    .copied()
                    .filter(|&index| rows[index].scope == group)
                    .collect();
                assert_eq!(
                    search_scoped(&rows, query, Some(group)),
                    expected,
                    "{query:?} {group:?}"
                );
            }
        }
    }

    #[test]
    fn shortcut_groups_preserve_search_and_clear_scroll_even_through_empty_results() {
        use ShortcutScope::{All, Apps, Gestures, Windows};
        let mut rows = vec![row("Mod1+Control+v", "clipboard_picker")];
        rows.extend((0..15).map(|n| row(&format!("Mod1+F{n}"), "minimize")));
        let mut guide = SystemUiState::shortcut_guide("Help", rows);
        guide.fit_shortcuts([400., 570.], 18.);
        assert_eq!(guide.scroll_list(2.5), Some(true));
        assert!(guide.set_shortcut_scope(Windows));
        assert_eq!(guide.pointer_scroll_fraction(), 0.);
        let page = guide.overlay_parts().scroll.unwrap();
        assert_eq!((page.first, page.total), (0, 15));
        assert!(guide.page_selection(1));
        assert!(!guide.set_shortcut_scope(Windows));
        assert_eq!(guide.overlay_parts().scroll.unwrap().first, page.visible);
        let query = r#"action:"clipboard history" -key:shift"#;
        for c in query.chars() {
            guide.push_char(c);
        }
        assert!(guide.overlay_parts().scroll.is_none());
        assert_eq!(guide.shortcut_rows()[0].action, "No matches in Windows");
        assert!(guide.set_shortcut_scope(Apps));
        assert_eq!(guide.search_query(), Some(query));
        assert_eq!(guide.shortcut_rows()[0].keys, "Alt+Ctrl+V");
        assert_eq!(guide.overlay_parts().title, "Apps  ·  1 of 1");
        assert_eq!(guide.clone().shortcut_scope(), Some(Apps));
        guide.set_shortcut_scope(Gestures);
        guide.clear_search_query();
        assert_eq!(guide.shortcut_scope(), Some(Gestures));
        assert_eq!(guide.shortcut_rows()[0].action, "No swipes configured");
        assert!(guide.set_shortcut_scope(All));
        assert_eq!(guide.overlay_parts().scroll.unwrap().total, 16);
        let mut info = SystemUiState::info("Help", vec!["Read only".to_owned()]);
        assert!(!info.set_shortcut_scope(Apps));
        assert!(info.shortcut_scope().is_none());
    }

    #[test]
    fn shortcut_pages_preserve_guard_alignment_and_clamp_after_resize() {
        let rows: Vec<_> = (0..60)
            .map(|n| row(&format!("Mod1+F{n}"), "calendar"))
            .collect();
        let mut guide = SystemUiState::shortcut_guide("Help", rows);
        guide.fit_shortcuts([400., 570.], 18.);
        let visible = guide.overlay_parts().scroll.unwrap().visible;
        assert!((1..28).contains(&visible));
        assert!(guide.page_selection(1));
        assert_eq!(guide.overlay_parts().scroll.unwrap().first, visible);
        assert_eq!(guide.scroll_list(0.5), Some(true));
        assert_eq!(guide.shortcut_rows().len(), visible + 1);
        assert_eq!(guide.shortcut_rows()[0].keys, format!("Alt+F{visible}"));
        assert_eq!(guide.scroll_list(1e6), Some(true));
        guide.fit_shortcuts([1600., 1200.], 18.);
        let end = guide.overlay_parts().scroll.unwrap();
        assert!(end.visible > visible);
        assert_eq!(end.first + end.visible, 60);
        assert_eq!(guide.shortcut_rows().last().unwrap().keys, "Alt+F59");
        for ch in "alt+f1".chars() {
            guide.push_char(ch);
        }
        assert_eq!(guide.overlay_parts().title, "Help  ·  1 of 60");
        assert_eq!(guide.shortcut_rows()[0].keys, "Alt+F1");
        guide.push_char('x');
        assert_eq!(guide.shortcut_rows()[0].action, NO_MATCH);
        assert!(guide.overlay_parts().scroll.is_none());
    }
}
