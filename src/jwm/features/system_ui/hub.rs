//! Translate the existing control catalog into a spatial presentation.
//! Tile indices include the same headings as the accessible list.

use super::*;
use crate::backend::compositor_common::system_ui_panel::hub::{
    HubGrid, INSET, Role, Tile, Transport,
};
use crate::jwm::features::{MediaState, PlaybackStatus, media::MediaRowClick};

/// The snapshot is scoped to one edit. A refresh supplies a new catalog,
/// while Escape restores the original selection by action, never by index.
#[derive(Debug)]
pub struct HubSearch {
    pub(super) query: String,
    pub(super) query_history: QueryHistory,
    catalog: Vec<ControlEntry>,
    origin: Option<ControlKind>,
}

impl HubSearch {
    pub(super) fn snapshot(&self) -> Box<Self> {
        Box::new(Self {
            query: self.query.clone(),
            query_history: Default::default(),
            catalog: self.catalog.clone(),
            origin: self.origin,
        })
    }
}

impl ControlKind {
    /// Search stable control names and aliases. A track title, device name
    /// or changing reading must never promote an unrelated action.
    pub(crate) fn search_terms(self) -> &'static str {
        use ControlKind::*;
        match self {
            Shell(route) => route.search_terms(),
            Network => "network wifi wi-fi wireless 网络 无线",
            Bluetooth => "bluetooth 蓝牙",
            Volume => "volume sound mute speaker audio 音量 声音 静音",
            Brightness => "brightness display backlight 亮度 显示 背光",
            BarPosition => "bar edge position placement 状态栏 位置 方向",
            BarThickness => "bar size thickness height 状态栏 大小 高度 状态栏大小 状态栏高度",
            BarPadding => "bar margin padding gap 状态栏 间距 边距",
            AudioOutput => "output audio speaker headphones sound 输出 扬声器 耳机 音频",
            AudioInput => "input audio microphone mic mute 输入 麦克风 录音 静音",
            Media => "now playing media music playback 播放 媒体 音乐",
            Battery => "battery charge power 电池 电量",
            Cpu => "cpu processor usage 处理器 占用",
            Memory => "memory ram usage 内存 占用",
            NetworkThroughput => "network i/o throughput speed upload download 网络 网速 上传 下载",
            PowerProfile => "power profile energy performance 电源 性能 节能",
            NightLight => "night light warm display blue filter 夜灯 夜间 护眼 蓝光",
            DoNotDisturb => "do not disturb dnd quiet notifications 免打扰 勿扰 通知",
            Caffeine => "caffeine stay awake prevent sleep idle 常亮 防休眠 保持唤醒",
            LockScreen => "lock screen 锁屏 锁定屏幕",
            LockMonitor => "lock this monitor display 锁定显示器",
            UnlockMonitor => "unlock monitor display 解锁显示器",
            Session => {
                "session power logout restart shutdown suspend 会话 电源 注销 重启 关机 挂起"
            }
        }
    }
}

impl SystemUiState {
    /// A hardware read or optimistic change can arrive while a filter
    /// hides its row. Apply the update to both views of this catalog.
    pub(super) fn update_hub_rows(
        &mut self,
        kind: ControlKind,
        mut edit: impl FnMut(&mut ControlEntry),
    ) {
        if let Self::ControlCenter {
            entries, search, ..
        } = self
        {
            let catalog = search.iter_mut().flat_map(|s| s.catalog.iter_mut());
            for entry in entries.iter_mut().chain(catalog).filter(|e| e.kind == kind) {
                edit(entry);
            }
        }
    }

    pub(crate) fn searching_hub(&self) -> bool {
        matches!(
            self,
            Self::ControlCenter {
                search: Some(_),
                ..
            }
        )
    }

    pub(crate) fn begin_hub_search(&mut self) -> bool {
        let Self::ControlCenter {
            shell_hub: true,
            entries,
            selected,
            armed,
            search,
            ..
        } = self
        else {
            return false;
        };
        if search.is_some() {
            return false;
        }
        *armed = false;
        *search = Some(Box::new(HubSearch {
            query: String::new(),
            query_history: Default::default(),
            origin: entries.get(*selected).map(|e| e.kind),
            catalog: entries.clone(),
        }));
        true
    }

    pub(crate) fn restore_hub_search(&mut self, old: &Self) {
        let Self::ControlCenter {
            search: Some(previous),
            ..
        } = old
        else {
            return;
        };
        if self.begin_hub_search()
            && let Self::ControlCenter {
                search: Some(search),
                ..
            } = self
        {
            search.origin = previous.origin;
            search.query.clone_from(&previous.query);
            search.query_history.clone_from(&previous.query_history);
            self.filter_hub();
        }
    }

    pub(crate) fn cancel_hub_search(&mut self) -> bool {
        let Self::ControlCenter {
            entries,
            armed,
            search,
            grid,
            ..
        } = self
        else {
            return false;
        };
        let Some(search) = search.take() else {
            return false;
        };
        *armed = false;
        *grid = None;
        *entries = search.catalog;
        self.restore_control_selection_kind(search.origin, 0);
        true
    }

    pub(crate) fn edit_hub_search(&mut self, ch: Option<char>) {
        let Self::ControlCenter {
            search: Some(search),
            ..
        } = self
        else {
            return;
        };
        let changed = match ch {
            Some(ch) => search.query_history.push(&mut search.query, ch),
            None => search.query_history.backspace(&mut search.query),
        };
        if changed {
            self.filter_hub();
        }
    }

    pub(super) fn filter_hub(&mut self) {
        let previous = self.selected_control();
        let Self::ControlCenter {
            entries,
            armed,
            grid,
            search: Some(search),
            ..
        } = self
        else {
            return;
        };
        *armed = false;
        *grid = None;
        let query = search.query.to_lowercase();
        entries.clear();
        entries.extend(
            search
                .catalog
                .iter()
                .filter(|entry| {
                    let terms = entry.kind.search_terms();
                    query.split_whitespace().all(|word| terms.contains(word))
                })
                .cloned(),
        );
        let target = if query.trim().is_empty() {
            search.origin
        } else {
            previous
        };
        self.restore_control_selection_kind(target, 0);
    }
}

fn label_value(entry: &ControlEntry, title: &str) -> String {
    // Only remove the fixed decoration and padding from the list label.
    // Actions and state always come from the typed entry.
    entry
        .label
        .split_once("  ")
        .map_or(entry.label.as_str(), |(_, s)| s)
        .strip_prefix(title)
        .unwrap_or(&entry.label)
        .trim()
        .to_owned()
}

/// Only stable control names participate in matching. The preview carries
/// safe display values, never live device names, network IDs or media titles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherControl {
    pub(crate) kind: ControlKind,
    pub(crate) title: &'static str,
    pub(super) value: String,
    pub(super) action: &'static str,
}

impl ControlEntry {
    pub(super) fn launcher_control(&self) -> Option<LauncherControl> {
        use ControlKind::*;
        let (title, action) = match self.kind {
            // The launcher already opens these pages directly.
            Shell(_) => return None,
            Volume => (
                "Volume",
                "Use ← and → to adjust the volume. Press Enter to mute or unmute.",
            ),
            Brightness => ("Brightness", "Use ← and → to adjust display brightness."),
            Network => (
                "Network",
                "In Control Center, press Enter to enable Wi-Fi or choose a network.",
            ),
            Bluetooth => (
                "Bluetooth",
                "In Control Center, press Enter to enable Bluetooth or choose a device.",
            ),
            Media => (
                "Now playing",
                "In Control Center, press Enter to play or pause. Use ← and → to change tracks.",
            ),
            BarPosition => (
                "Bar edge",
                "Use ← and → to move the bar on this screen. Changes save automatically.",
            ),
            BarThickness => (
                "Bar size",
                "Use ← and → to resize the bar on all screens. Changes save automatically.",
            ),
            BarPadding => (
                "Bar margin",
                "Use ← and → to adjust the margin on all screens. Changes save automatically.",
            ),
            AudioOutput => (
                "Audio output",
                "In Control Center, press Enter to choose a playback device.",
            ),
            AudioInput => (
                "Audio input",
                "In Control Center, press Enter to choose a microphone. Press M to mute or unmute.",
            ),
            PowerProfile => (
                "Power Profile",
                "Use ← and → to cycle through available power profiles.",
            ),
            NightLight => (
                "Night Light",
                "In Control Center, press Enter to turn the warmer display colors on or off.",
            ),
            DoNotDisturb => (
                "Do Not Disturb",
                "In Control Center, press Enter to silence or resume notifications.",
            ),
            Caffeine => (
                "Caffeine",
                "In Control Center, press Enter to keep the computer awake or resume normal sleep.",
            ),
            Battery => ("Battery", "Check the battery charge and power source."),
            Cpu => ("CPU", "Check processor usage."),
            Memory => ("Memory", "Check how much memory is in use."),
            NetworkThroughput => ("Network I/O", "Check upload and download speeds."),
            LockScreen => (
                "Lock Screen",
                "Press Enter again in Control Center to lock the desktop.",
            ),
            LockMonitor => (
                "Lock This Monitor",
                "Press Enter again in Control Center to lock the current display.",
            ),
            UnlockMonitor => (
                "Unlock Monitor",
                "In Control Center, press Enter to open the password prompt for the last locked display.",
            ),
            Session => (
                "Session",
                "In Control Center, press Enter to view session and power options.",
            ),
        };
        let value = match self.kind {
            Volume if self.enabled => "Muted".into(),
            Volume | Brightness | Battery => format!("{}%", self.percent),
            BarPosition | BarThickness | BarPadding => label_value(self, title)
                .trim_start_matches("· ")
                .replace("[ ", "· ")
                .trim_end_matches(" ]")
                .replace("all screens  ", "all screens · ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            Network | Bluetooth | NightLight | DoNotDisturb | Caffeine => {
                if self.enabled { "On" } else { "Off" }.into()
            }
            Media => if self.enabled { "Playing" } else { "Paused" }.into(),
            _ => String::new(),
        };
        Some(LauncherControl {
            kind: self.kind,
            title,
            value,
            action,
        })
    }
}

fn tile(
    entry: &ControlEntry,
    armed: bool,
    media: Option<&MediaState>,
    font: &str,
    px: f32,
) -> Option<Tile> {
    use ControlKind::*;
    let value = |title: &str| Tile::new(Role::Control, title, label_value(entry, title));
    let toggle = |title| Tile::new(Role::Switch(entry.enabled), title, "");
    Some(match entry.kind {
        Shell(route) => {
            let status = label_value(entry, route.label());
            let status = status
                .rsplit_once(" [")
                .map_or(status.as_str(), |(s, _)| s.trim_end());
            Tile::new(
                Role::Route(route.shortcut().to_ascii_uppercase()),
                route.label(),
                status,
            )
        }
        Media => {
            let state = media?;
            let position = state.position_label();
            let time_width = position.as_deref().map_or(0., |s| {
                crate::backend::compositor_font::measure_ui_text_width(
                    s,
                    font,
                    (px * 0.84).round().max(14.),
                ) as f32
                    + 12.
            });
            let controls = Transport {
                playing: state.status == PlaybackStatus::Playing,
                previous: state.can_go_previous,
                next: state.can_go_next,
                multiple: state.players.len() >= 2,
                progress: state
                    .position_us
                    .zip(state.length_us)
                    .filter(|(_, len)| *len > 0)
                    .map(|(pos, len)| (pos as f32 / len as f32).clamp(0., 1.)),
                position,
                time_width,
                button: (px * 2.).round().max(32.),
            };
            let title = if state.title.is_empty() {
                state.track_label()
            } else {
                state.title.clone()
            };
            let detail = if !state.artist.is_empty() && !state.title.is_empty() {
                &state.artist
            } else {
                &state.identity
            };
            Tile::new(Role::Media(controls), title, detail)
        }
        Network => value("Network"),
        Bluetooth if armed => Tile::new(Role::Control, "Bluetooth", "Confirm off"),
        Bluetooth => Tile::new(
            Role::Control,
            "Bluetooth",
            if entry.enabled { "On" } else { "Off" },
        ),
        NightLight => toggle("Night Light"),
        DoNotDisturb => toggle("Do Not Disturb"),
        Caffeine => toggle("Caffeine"),
        Volume | Brightness => Tile::new(
            Role::Slider,
            if entry.kind == Volume {
                "Volume"
            } else {
                "Brightness"
            },
            if entry.kind == Volume && entry.enabled {
                "Muted".into()
            } else {
                format!("{}%", entry.percent)
            },
        ),
        BarPosition => Tile::new(
            Role::Control,
            "Bar edge",
            label_value(entry, "Bar edge")
                .trim_start_matches("· ")
                .replace("[ ", "· ")
                .trim_end_matches(" ]"),
        ),
        BarThickness | BarPadding => {
            let title = if entry.kind == BarThickness {
                "Bar size"
            } else {
                "Bar margin"
            };
            Tile::new(
                Role::Control,
                title,
                label_value(entry, title).trim_start_matches("· "),
            )
        }
        AudioOutput => value("Output"),
        AudioInput => Tile::new(
            Role::Microphone(entry.label.starts_with('\u{f131}')),
            "Input",
            label_value(entry, "Input"),
        ),
        Battery | Cpu | Memory | NetworkThroughput => {
            let title = match entry.kind {
                Battery => "Battery",
                Cpu => "CPU",
                Memory => "Memory",
                _ => "Network I/O",
            };
            Tile::new(
                Role::Reading,
                title,
                label_value(entry, title)
                    .replace('\u{f063}', "↓")
                    .replace('\u{f062}', "↑"),
            )
        }
        PowerProfile => value("Power Profile"),
        LockScreen => Tile::new(Role::Session, "Lock Screen", ""),
        LockMonitor => Tile::new(Role::Session, "Lock This Monitor", ""),
        UnlockMonitor => Tile::new(Role::Session, label_value(entry, ""), ""),
        Session => Tile::new(Role::Session, "Session…", ""),
    })
}

impl SystemUiState {
    pub(crate) fn prepare_hub_grid(
        &mut self,
        viewport: [f32; 2],
        scale: f32,
        font: &str,
        px: f32,
        media: Option<&MediaState>,
    ) {
        let Self::ControlCenter {
            shell_hub: true,
            entries,
            selected,
            armed,
            visible_lines,
            search,
            grid,
            ..
        } = self
        else {
            return;
        };
        let mut tiles = Vec::with_capacity(entries.len() + 6);
        let mut last = None;
        *grid = None;
        for (i, entry) in entries.iter().enumerate() {
            let section = control_section(entry.kind);
            if last != Some(section) {
                let title = match section {
                    ControlSection::Shell => "Shortcuts",
                    ControlSection::NowPlaying => "Now playing",
                    ControlSection::QuickSettings => "Quick settings",
                    ControlSection::SoundDisplay => "Sound & display",
                    ControlSection::System => "System",
                    ControlSection::Session => "Session",
                };
                tiles.push(Tile::new(Role::Heading, title, ""));
                last = Some(section);
            }
            let Some(mut tile) = tile(entry, *armed && i == *selected, media, font, px) else {
                return;
            };
            tile.icon = match entry.kind {
                ControlKind::NightLight => Some('☾'),
                ControlKind::DoNotDisturb => Some('⊖'),
                ControlKind::Caffeine => Some('☕'),
                ControlKind::BarPosition => Some('▔'),
                ControlKind::BarThickness => Some('↕'),
                ControlKind::BarPadding => Some('↔'),
                ControlKind::Cpu => Some('▣'),
                ControlKind::NetworkThroughput => Some('⇅'),
                ControlKind::Memory => Some('▤'),
                _ => None,
            };
            tiles.push(tile);
        }
        let plan = if search.as_ref().is_some_and(|s| !s.query.trim().is_empty()) {
            HubGrid::results(tiles, viewport, scale, px)
        } else {
            HubGrid::build(tiles, viewport, scale, px)
        };
        if let Some(plan) = plan {
            *visible_lines = plan.tiles.len();
            *grid = Some(Arc::new(plan));
        }
    }

    pub(crate) fn hub_grid(&self) -> Option<&Arc<HubGrid>> {
        match self {
            Self::ControlCenter {
                shell_hub: true,
                grid,
                ..
            } => grid.as_ref(),
            _ => None,
        }
    }

    /// Left and Right remain adjustments on radios, sliders and transport.
    pub(crate) fn navigate_hub_grid(&mut self, dx: i32, dy: i32) -> bool {
        let Self::ControlCenter {
            grid: Some(grid),
            selected,
            ..
        } = self
        else {
            return false;
        };
        let index = grid
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| t.role != Role::Heading)
            .nth(*selected)
            .map(|(i, _)| i);
        let Some(next) = index.and_then(|i| grid.neighbor(i, dx, dy)) else {
            return false;
        };
        self.select_visible_row(next).is_some()
    }

    pub(crate) fn hub_media_click(&self, text_x: f32, state: &MediaState) -> Option<MediaRowClick> {
        let (_, tile) = self.hub_grid()?.media()?;
        let Role::Media(controls) = &tile.role else {
            return None;
        };
        let offset = text_x + INSET - controls.start(tile.rect[2]);
        if offset < 0. {
            if state.can_seek
                && offset >= -controls.time_width
                && controls.time_width > 0.
                && let Some(length) = state.length_us.filter(|l| *l > 0)
            {
                let fraction = 1. + offset / controls.time_width;
                return Some(MediaRowClick::Seek(
                    (f64::from(fraction) * length as f64).round() as i64,
                ));
            }
            return Some(MediaRowClick::PlayPause);
        }
        Some(match (offset / controls.button).floor() as usize {
            0 if controls.previous => MediaRowClick::Previous,
            2 if controls.next => MediaRowClick::Next,
            3 if controls.multiple => MediaRowClick::Cycle,
            4 if controls.multiple => MediaRowClick::OpenPicker,
            _ => MediaRowClick::PlayPause,
        })
    }

    pub(crate) fn hub_hint(&self) -> &'static str {
        if self.control_is_armed() {
            return "← / → again to turn off Bluetooth    Esc  cancel";
        }
        if self.searching_hub() {
            return match self.selected_control() {
                None => "Ctrl+U  clear    Esc  back",
                Some(ControlKind::Brightness) => "← / →  adjust    Tab  next    Esc  back",
                Some(ControlKind::Volume) => "← / →  adjust    Enter  mute    Esc  back",
                Some(
                    ControlKind::Battery
                    | ControlKind::Cpu
                    | ControlKind::Memory
                    | ControlKind::NetworkThroughput,
                ) => "Tab  next    Ctrl+U  clear    Esc  back",
                Some(ControlKind::Bluetooth | ControlKind::Network) => {
                    "← / →  toggle radio    Enter  open or enable    Esc  back"
                }
                _ => "Tab  next    Enter  select    Esc  back",
            };
        }
        match self.selected_control() {
            Some(ControlKind::Media)
                if self
                    .hub_grid()
                    .and_then(|g| g.media())
                    .is_some_and(|(_, tile)| matches!(&tile.role,Role::Media(t) if t.multiple)) =>
            {
                "← / →  change track    Enter  play / pause    P  next player    O  players"
            }
            Some(ControlKind::Media) => "← / →  change track    Enter  play / pause    Esc  close",
            Some(ControlKind::AudioInput) => {
                "M  mute microphone    Enter  choose input    Esc  close"
            }
            Some(ControlKind::Volume) => "← / →  adjust    Enter  mute    Tab  next    Esc  close",
            Some(ControlKind::Brightness) => "← / →  adjust    Tab  next    Esc  close",
            Some(ControlKind::Bluetooth | ControlKind::Network) => {
                "← / →  toggle radio    Enter  open or enable    Tab  next    Esc  close"
            }
            Some(
                ControlKind::BarPosition | ControlKind::BarThickness | ControlKind::BarPadding,
            ) => "← / →  adjust    Enter  next    Saved automatically    Esc  close",
            _ => "Arrow keys  navigate    Tab  next    Enter  select    Esc  close",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::connectivity::{BluetoothState, NetworkState};
    const FONT: &str = "DejaVu Sans 11";

    fn hub(media: Option<&MediaState>) -> SystemUiState {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            clipboard_count: Some(3),
            network: Some(&NetworkState::default()),
            bluetooth: Some(&BluetoothState {
                present: true,
                powered: true,
            }),
            volume: Some((42, false)),
            brightness: Some(70),
            audio_input: Some("Input device"),
            audio_output: Some("Output device"),
            media,
            ..Default::default()
        });
        state.prepare_hub_grid([1280., 800.], 1.5, FONT, 18., media);
        state
    }

    #[test]
    fn hub_search_restores_selection_and_keeps_hidden_readings_current() {
        let mut state = hub(None);
        state.restore_control_selection_kind(Some(ControlKind::Volume), 0);
        assert!(state.begin_hub_search());
        for ch in "勿扰".chars() {
            state.edit_hub_search(Some(ch));
        }
        assert_eq!(state.selected_control(), Some(ControlKind::DoNotDisturb));
        state.prepare_hub_grid([1280., 800.], 1.5, FONT, 18., None);
        let grid = state.hub_grid().unwrap();
        assert_eq!(grid.tiles.len(), 2);
        let [x, y, w, h] = grid.tiles[1].rect;
        assert_eq!(grid.hit(x + w / 2., y + h / 2.).unwrap().0, 1);
        assert_eq!(
            state.control_at_visible_row(1),
            Some(ControlKind::DoNotDisturb)
        );
        state.update_control(ControlKind::Volume, 71, false);
        state.update_control_label(ControlKind::AudioInput, "Studio microphone".into());
        state.update_control(ControlKind::DoNotDisturb, 0, true);
        for ch in "e\u{301}".chars() {
            state.edit_hub_search(Some(ch));
        }
        assert_eq!(state.selected_control(), None);
        assert_eq!(state.overlay_parts().selected, None);
        assert_eq!(state.visible_row_target(0), None);
        assert_eq!(state.activate_control(), None);
        state.edit_hub_search(None);
        assert_eq!(state.selected_control(), Some(ControlKind::DoNotDisturb));
        assert!(state.cancel_hub_search());
        assert_eq!(state.selected_control(), Some(ControlKind::Volume));
        let SystemUiState::ControlCenter { entries, .. } = state else {
            unreachable!()
        };
        let get = |kind| entries.iter().find(|e| e.kind == kind).unwrap();
        assert!(get(ControlKind::DoNotDisturb).enabled);
        assert_eq!(get(ControlKind::Volume).percent, 71);
        assert_eq!(get(ControlKind::AudioInput).label, "Studio microphone");
    }

    #[test]
    fn hub_search_tracks_hardware_and_does_not_match_untrusted_status_text() {
        let mut old = hub(None);
        old.begin_hub_search();
        for ch in "MIC 音".chars() {
            old.edit_hub_search(Some(ch));
        }
        assert_eq!(old.selected_control(), Some(ControlKind::AudioInput));
        let mut rebuilt = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            wallpaper: Some("MIC 音"),
            ..Default::default()
        });
        rebuilt.restore_hub_search(&old);
        assert_eq!(rebuilt.search_query(), Some("MIC 音"));
        assert_eq!(rebuilt.selected_control(), None);
        let mut restored = hub(None);
        restored.restore_hub_search(&rebuilt);
        assert_eq!(restored.selected_control(), Some(ControlKind::AudioInput));
        let clips = crate::jwm::features::ClipboardHistory::new();
        let notices = crate::jwm::features::NotificationCenter::new();
        assert!(
            !restored
                .clone()
                .revise_search_query(QueryRevision::Undo, &clips, &notices)
        );
        assert!(restored.revise_search_query(QueryRevision::Undo, &clips, &notices));
        assert_eq!(restored.search_query(), Some("MIC "));
        assert!(restored.revise_search_query(QueryRevision::Redo, &clips, &notices));
        assert_eq!(restored.search_query(), Some("MIC 音"));
        restored.clear_search_query();
        for _ in 0..MAX_SHELL_QUERY_CHARS + 5 {
            restored.edit_hub_search(Some('字'));
        }
        assert_eq!(
            restored.search_query().unwrap().chars().count(),
            MAX_SHELL_QUERY_CHARS
        );
        assert!(restored.cancel_hub_search());
        assert_eq!(restored.search_query(), None);
    }

    #[test]
    fn laptop_hub_grid_fits_at_thirteen_points_and_returns_to_a_list_on_small_outputs() {
        let mut state = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            clipboard_count: Some(1),
            status_bar: Some(BarControls {
                monitor: 0,
                position: xbar_core::placement::BarEdge::Top,
                thickness: 40,
                padding: 6,
            }),
            ..Default::default()
        });
        let font = "Noto Sans 13";
        let px = crate::backend::compositor_font::ui_font_pixel_size(font);
        state.prepare_hub_grid([1280., 800.], 1., font, px, None);
        let grid = state
            .hub_grid()
            .expect("the compact route rows fit a laptop");
        assert_eq!(
            grid.tiles
                .iter()
                .filter(|t| matches!(t.role, Role::Route(_)))
                .count(),
            9
        );
        assert!(
            grid.tiles
                .iter()
                .filter(|t| t.role != Role::Heading)
                .all(|t| t.rect[3] >= 30.)
        );
        state.set_shell_hub_height_budget(Some(480.), px);
        state.prepare_hub_grid([640., 480.], 1., font, px, None);
        assert!(state.hub_grid().is_none());
        assert!(state.overlay_parts().scroll.is_some());
        assert!(state.begin_hub_search());
        for ch in "bar".chars() {
            state.edit_hub_search(Some(ch));
        }
        state.prepare_hub_grid([640., 480.], 1., font, px, None);
        assert_eq!(
            state.control_at_visible_row(1),
            Some(ControlKind::BarPosition)
        );
        assert_eq!(
            state.control_at_visible_row(3),
            Some(ControlKind::BarPadding)
        );
    }

    #[test]
    fn grid_preserves_control_identity_and_excludes_headings_and_gutters() {
        let mut state = hub(None);
        let grid = state.hub_grid().unwrap().clone();
        assert_eq!(grid.tiles.len(), state.overlay_parts().items.len());
        for (index, tile) in grid.tiles.iter().enumerate() {
            let [x, y, w, h] = tile.rect;
            assert!(
                x >= 0. && y >= 0. && x + w <= grid.size[0] + 0.01 && y + h <= grid.size[1] + 0.01
            );
            for other in &grid.tiles[..index] {
                assert!(
                    crate::backend::compositor_common::system_ui_panel::clip_rect(
                        tile.rect, other.rect
                    )
                    .is_none()
                );
            }
            let point = grid.hit(x + w / 2., y + h / 2.);
            if tile.role == Role::Heading {
                assert!(point.is_none());
                assert!(state.visible_row_target(index).is_none());
            } else {
                assert_eq!(point.unwrap().0, index);
                let kind = state.control_at_visible_row(index).unwrap();
                state.select_visible_row(index).unwrap();
                assert_eq!(state.selected_control(), Some(kind));
            }
        }
        assert!(grid.hit(grid.tiles[1].rect[2] + 4., 60.).is_none());
        assert!(grid.hit(f32::NAN, 42.).is_none());
        state.set_shell_hub_height_budget(Some(580.), 18.);
        state.prepare_hub_grid([640., 580.], 1., FONT, 18., None);
        assert!(state.hub_grid().is_none());
        assert!(state.overlay_parts().scroll.unwrap().total > 0);
        assert_eq!(state.selected_control(), Some(ControlKind::Session));
    }

    #[test]
    fn grid_navigation_and_confirmation_follow_the_selected_action() {
        let mut state = hub(None);
        assert!(state.navigate_hub_grid(1, 0));
        assert_eq!(state.selected_control(), Some(ControlKind::Network));
        assert!(state.navigate_hub_grid(1, 0));
        assert_eq!(state.selected_control(), Some(ControlKind::Bluetooth));
        assert_eq!(state.activate_control(), None);
        assert!(state.control_is_armed());
        assert!(state.navigate_hub_grid(0, 1));
        assert_eq!(state.selected_control(), Some(ControlKind::DoNotDisturb));
        assert!(!state.control_is_armed());
        assert!(state.navigate_hub_grid(-1, 0));
        assert_eq!(state.selected_control(), Some(ControlKind::NightLight));
    }

    #[test]
    fn grid_rail_tracks_real_coordinates_and_clamps_drag_ends() {
        let state = hub(None);
        let grid = state.hub_grid().unwrap();
        for kind in [ControlKind::Brightness, ControlKind::Volume] {
            let rail = state
                .control_rail(kind, grid.tiles.len(), FONT, 18., false)
                .unwrap();
            let [x, y, w, h] = grid.slider([0.; 2], rail.row, 0.5, false).unwrap().track;
            for n in [0, 25, 50, 75, 100] {
                let (i, offset) = grid.hit(x + w * f32::from(n) / 100., y + h / 2.).unwrap();
                assert_eq!(
                    state.slider_press_at_visible_row(i, offset, FONT, 18.),
                    Some((kind, n))
                );
            }
            assert_eq!(
                state.slider_press_at_visible_row(rail.row, 0., FONT, 18.),
                None
            );
            assert_eq!(state.slider_drag_value(kind, -100., FONT, 18.), Some(0));
            assert_eq!(state.slider_drag_value(kind, 2000., FONT, 18.), Some(100));
        }
    }

    #[test]
    fn media_card_time_and_transport_are_separate_targets() {
        let media = MediaState {
            player: "player".into(),
            title: "A long track name".repeat(32),
            artist: "Artist".into(),
            can_go_previous: true,
            can_go_next: true,
            can_seek: true,
            position_us: Some(30_000_000),
            length_us: Some(120_000_000),
            players: vec!["player".into(), "other".into()],
            ..Default::default()
        };
        let state = hub(Some(&media));
        let (_, tile) = state.hub_grid().unwrap().media().unwrap();
        let Role::Media(t) = &tile.role else {
            panic!("media tile")
        };
        let start = t.start(tile.rect[2]) - INSET;
        let click = |x| state.hub_media_click(x, &media).unwrap();
        assert_eq!(click(0.), MediaRowClick::PlayPause);
        assert_eq!(
            click(start - t.time_width * 0.5),
            MediaRowClick::Seek(60_000_000)
        );
        for (index, action) in [
            MediaRowClick::Previous,
            MediaRowClick::PlayPause,
            MediaRowClick::Next,
            MediaRowClick::Cycle,
            MediaRowClick::OpenPicker,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(click(start + t.button * (index as f32 + 0.5)), action);
        }
    }
}
