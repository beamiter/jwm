//! Quickshell-inspired navigation for JWM's native shell.
//!
//! DMS, Noctalia, Caelestia and end-4 all converge on one useful interaction:
//! a single surface routes to apps, notifications, clipboard, calendar and
//! appearance controls. JWM keeps that interaction but implements it in its
//! own Rust state machine, without a QML runtime or shell command evaluation.

use std::path::Path;

const MAX_STATUS_CHARS: usize = 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellHubRoute {
    Applications,
    Notifications,
    Clipboard,
    Calendar,
    Wallpaper,
    /// After Wallpaper: Theme lists the known `appearance.ui_theme` values.
    Theme,
    AgentSessions,
    RemoteControl,
    Music,
    Video,
    LiveActivities,
}

impl ShellHubRoute {
    pub const ALL: [Self; 11] = [
        Self::Applications,
        Self::Notifications,
        Self::Clipboard,
        Self::Calendar,
        Self::Wallpaper,
        Self::Theme,
        Self::AgentSessions,
        Self::RemoteControl,
        Self::Music,
        Self::Video,
        Self::LiveActivities,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Applications => "Applications",
            Self::Notifications => "Notifications",
            Self::Clipboard => "Clipboard",
            Self::Calendar => "Calendar",
            Self::Wallpaper => "Wallpaper",
            Self::Theme => "Theme",
            Self::AgentSessions => "Agent sessions",
            Self::RemoteControl => "Remote Control",
            Self::Music => "Music",
            Self::Video => "Video",
            Self::LiveActivities => "Live activities",
        }
    }

    /// Use the same vocabulary in launcher settings and Control Center.
    pub(crate) const fn search_terms(self) -> &'static str {
        match self {
            Self::Theme => "theme appearance font color 主题 外观 字体 颜色",
            Self::Wallpaper => "wallpaper background 壁纸 背景",
            Self::Notifications => "notifications 通知",
            Self::Clipboard => "clipboard 剪贴板",
            Self::Calendar => "calendar 日历",
            Self::Music => "music audio media 音乐 音频 媒体",
            Self::Video => "video player 视频 播放器",
            Self::LiveActivities => "live activities island activity 灵动岛 实时活动",
            Self::AgentSessions => "agents sessions 会话 终端 智能体",
            Self::RemoteControl => "remote control desktop ssh 远程 远控 控制 桌面",
            Self::Applications => "applications launcher apps 应用 启动器",
        }
    }

    #[must_use]
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Applications => "\u{f135}",  // rocket
            Self::Notifications => "\u{f0f3}", // bell
            Self::Clipboard => "\u{f0ea}",     // clipboard
            Self::Calendar => "\u{f073}",      // calendar
            Self::Wallpaper => "\u{f03e}",     // image
            Self::AgentSessions => "\u{f121}",
            Self::RemoteControl => "\u{f108}",
            Self::Theme => "\u{f1fc}", // paint-brush (FA-4, <0xf600)
            Self::Music => "\u{f001}",
            Self::LiveActivities => "\u{f201}",
            Self::Video => "\u{f008}",
        }
    }

    #[must_use]
    pub const fn shortcut(self) -> char {
        match self {
            Self::Applications => 'a',
            Self::Notifications => 'n',
            Self::Clipboard => 'c',
            Self::Calendar => 'd',
            Self::Wallpaper => 'w',
            Self::Theme => 't',
            Self::AgentSessions => 'g',
            Self::RemoteControl => 'r',
            // M already mutes the Volume/Input rows in the control center.
            Self::Music => 'u',
            Self::Video => 'v',
            Self::LiveActivities => 'l',
        }
    }

    #[must_use]
    pub fn from_shortcut(ch: char) -> Option<Self> {
        match ch.to_ascii_lowercase() {
            'a' => Some(Self::Applications),
            'n' => Some(Self::Notifications),
            'c' => Some(Self::Clipboard),
            'd' => Some(Self::Calendar),
            'w' => Some(Self::Wallpaper),
            't' => Some(Self::Theme),
            'g' => Some(Self::AgentSessions),
            'r' => Some(Self::RemoteControl),
            'u' => Some(Self::Music),
            'v' => Some(Self::Video),
            'l' => Some(Self::LiveActivities),
            _ => None,
        }
    }

    /// A compact action row with the same information density as a shell tile.
    #[must_use]
    pub fn row(self, count: Option<usize>, detail: Option<&str>) -> String {
        let status = match self {
            Self::Applications => "search & run".to_string(),
            Self::AgentSessions => "registered terminal sessions".to_string(),
            Self::RemoteControl => "choose a computer".to_string(),
            Self::Notifications => match count.unwrap_or_default() {
                0 => "all clear".to_string(),
                n => format!("{n} waiting"),
            },
            Self::Clipboard => match count.unwrap_or_default() {
                0 => "empty".to_string(),
                n => format!("{n} saved"),
            },
            Self::Calendar => "month view".to_string(),
            Self::Wallpaper => detail
                .and_then(|path| Path::new(path).file_name())
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .map(compact_status)
                .unwrap_or_else(|| "choose image".to_string()),
            Self::Theme => detail
                .filter(|name| !name.is_empty())
                .map(compact_status)
                .unwrap_or_else(|| "choose theme".to_string()),
            Self::Music => "browse & play".into(),
            Self::Video => "browse & watch".into(),
            Self::LiveActivities => "review activity".into(),
        };
        let shortcut = self.shortcut().to_ascii_uppercase();
        format!(
            "{}  {:<18} {:<24} [{shortcut}]  \u{f054}",
            self.icon(),
            self.label(),
            compact_status(&status)
        )
    }
}

/// Resolve only the two fixed decorations in a rendered Shell Hub route.
/// Status text (such as a wallpaper filename) is not an icon, even if it
/// contains a question mark or private-use code point.
pub(crate) fn use_shell_hub_route_icon_fallback(
    row: &mut String,
    mut has_glyph: impl FnMut(char) -> bool,
) {
    const CHEVRON: char = '\u{f054}';
    let Some(route) = ShellHubRoute::ALL.into_iter().find(|route| {
        row.strip_prefix(route.icon())
            .and_then(|rest| rest.strip_prefix("  "))
            .and_then(|rest| rest.strip_prefix(route.label()))
            .is_some_and(|rest| rest.starts_with(' '))
    }) else {
        return;
    };
    let shortcut = route.shortcut().to_ascii_uppercase();
    if !row.ends_with(&format!("[{shortcut}]  {CHEVRON}")) {
        return;
    }
    let icon = route.icon().chars().next().expect("route has an icon");
    if !has_glyph(icon) {
        let mark = match route {
            ShellHubRoute::Applications => "+",
            ShellHubRoute::Notifications => "!",
            ShellHubRoute::Clipboard | ShellHubRoute::Calendar => "#",
            ShellHubRoute::Wallpaper => "~",
            ShellHubRoute::Theme => "*",
            ShellHubRoute::AgentSessions => "$",
            ShellHubRoute::RemoteControl => "@",
            ShellHubRoute::Music | ShellHubRoute::Video => ">",
            ShellHubRoute::LiveActivities => "~",
        };
        row.replace_range(..icon.len_utf8(), mark);
    }
    if !has_glyph(CHEVRON) {
        row.truncate(row.len() - CHEVRON.len_utf8());
        row.push('>');
    }
}

#[cfg(test)]
mod route_icon_fallback_tests {
    use super::*;

    #[test]
    fn route_icons_keep_supported_glyphs_and_replace_only_unsupported_decorations() {
        for route in ShellHubRoute::ALL {
            let original = route.row(Some(2), Some("家?.png"));
            let mut row = original.clone();
            use_shell_hub_route_icon_fallback(&mut row, |ch| ch == '\u{f054}');
            assert!(row.as_bytes()[0].is_ascii_graphic());
            assert_eq!(&row[1..], &original[route.icon().len()..]);

            let mut row = original.clone();
            use_shell_hub_route_icon_fallback(&mut row, |ch| ch != '\u{f054}');
            assert_eq!(&row[..row.len() - 1], original.trim_end_matches('\u{f054}'));
            assert!(row.ends_with('>'));

            let mut row = original.clone();
            use_shell_hub_route_icon_fallback(&mut row, |_| true);
            assert_eq!(row, original);
        }
    }

    #[test]
    fn route_icon_fallback_does_not_rewrite_status_or_unrelated_rows() {
        let mut row = ShellHubRoute::Wallpaper.row(None, Some("家?.png"));
        use_shell_hub_route_icon_fallback(&mut row, |_| false);
        assert!(row.contains("家?.png"));
        assert!(row.ends_with("[W]  >"));
        for label in [
            "\u{f03e}  Wallpaper  家?",
            "\u{f03e}  Wallpaper? [W]  \u{f054}",
        ] {
            let mut row = label.to_owned();
            use_shell_hub_route_icon_fallback(&mut row, |_| panic!("unexpected lookup"));
            assert_eq!(&row, label);
        }
    }
}

/// One Theme picker row: the canonical theme id, marked when it is current.
#[must_use]
pub fn theme_picker_row(theme: &str, current: &str) -> String {
    if theme == current {
        format!("{theme} [current]")
    } else {
        theme.to_string()
    }
}

fn compact_status(text: &str) -> String {
    if text.chars().count() <= MAX_STATUS_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_STATUS_CHARS - 1).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_are_case_insensitive_and_unique() {
        let mut seen = [false; 26];
        for route in ShellHubRoute::ALL {
            let index = (route.shortcut() as u8 - b'a') as usize;
            assert!(
                !seen[index],
                "shortcut '{}' is claimed twice",
                route.shortcut()
            );
            seen[index] = true;
            assert_eq!(ShellHubRoute::from_shortcut(route.shortcut()), Some(route));
            assert_eq!(
                ShellHubRoute::from_shortcut(route.shortcut().to_ascii_uppercase()),
                Some(route)
            );
        }
        assert_eq!(ShellHubRoute::from_shortcut('x'), None);
        assert_eq!(
            ShellHubRoute::from_shortcut('t'),
            Some(ShellHubRoute::Theme)
        );
    }

    #[test]
    fn rows_show_live_badges_and_only_the_wallpaper_file_name() {
        let notifications = ShellHubRoute::Notifications.row(Some(7), None);
        assert!(notifications.contains("7 waiting"));
        assert!(notifications.contains("[N]"));

        let wallpaper =
            ShellHubRoute::Wallpaper.row(None, Some("/home/user/Pictures/aurora-night.png"));
        assert!(wallpaper.contains("aurora-night.png"));
        assert!(!wallpaper.contains("/home/user"));

        let theme = ShellHubRoute::Theme.row(None, Some("tokyo-night"));
        assert!(theme.contains("tokyo-night"));
        assert!(theme.contains("[T]"));
        assert!(theme.contains(ShellHubRoute::Theme.icon()));
    }

    #[test]
    fn long_status_text_is_bounded() {
        let row = ShellHubRoute::Wallpaper.row(
            None,
            Some("/tmp/a-wallpaper-name-that-is-far-too-wide-for-the-card.png"),
        );
        assert!(row.contains('\u{2026}'));
        assert!(!row.contains("far-too-wide-for-the-card.png"));
    }

    #[test]
    fn theme_picker_row_marks_the_current_theme() {
        assert_eq!(theme_picker_row("glass", "glass"), "glass [current]");
        assert_eq!(theme_picker_row("nord", "glass"), "nord");
        assert_eq!(theme_picker_row("paper", "nord"), "paper");
    }
}
