//! The appearance catalog stays independent of the filtered viewport. Only
//! the preset key crosses the preview boundary, never a displayed row number.
use super::{ListKind, ListRow, RowData, SystemUiState};
use crate::backend::api::PreviewAction;
use crate::config::{Config, KNOWN_UI_THEMES};
use crate::jwm::features::theme_preview::{PRESETS, matches_choice};

fn aliases(key: &str) -> &'static str {
    match key {
        "material" => "theme 主题 材质",
        "glass" => "theme light 主题 玻璃 浅色",
        "glass-dark" => "theme 主题 深色玻璃 暗色",
        "aurora" => "theme 主题 极光",
        "nord" => "theme 主题 北欧",
        "tokyo-night" => "theme 主题 东京夜色",
        "paper" => "theme light 主题 纸张 浅色",
        "@density:compact" => "spacing gaps bar 密度 间距 紧凑 栏高",
        "@density:comfortable" => "spacing gaps bar 密度 间距 舒适 栏高",
        "@density:spacious" => "spacing gaps bar 密度 间距 宽松 栏高",
        "@control-center:solid" => "opaque 控制中心 背景 纯色 不透明",
        "@control-center:theme" => "控制中心 背景 默认 跟随主题",
        "@motion:reduced" => "animations off reduce 动效 动画 减少 关闭",
        "@motion:normal" => "animations on 动效 动画 正常 开启",
        "@effects:low" => "performance 特效 低功耗 模糊 阴影 发光",
        "@effects:balanced" => "performance 特效 均衡 模糊 阴影 发光",
        "@effects:rich" => "performance 特效 丰富 模糊 阴影 发光",
        "@save" => "保存",
        "@keep" => "保留 本次会话",
        "@cancel" => "撤销 取消 还原 revert",
        _ if key.starts_with("@font:") => "text size 字体 字号 文字",
        _ if key.starts_with("@surface:") => "opacity 透明度 不透明度",
        _ => "",
    }
}

fn matches_filter(key: &str, label: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    // The badge is not a keyword. A preview must not remove its own result.
    let label = label.trim_end_matches("  [current]").to_lowercase();
    query
        .split_whitespace()
        .all(|word| key.contains(word) || label.contains(word) || aliases(key).contains(word))
}

fn catalog(config: &Config) -> Vec<ListRow> {
    let values = config.appearance_values();
    KNOWN_UI_THEMES
        .iter()
        .map(|&key| (key, key))
        .chain(PRESETS.iter().copied())
        .map(|(key, label)| {
            let mut text = if key.starts_with('@') {
                label.to_owned()
            } else {
                let name = key
                    .split('-')
                    .map(|part| {
                        let mut chars = part.chars();
                        let first = chars.next().unwrap_or_default().to_ascii_uppercase();
                        format!("{first}{}", chars.as_str())
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("Theme · {name}")
            };
            if matches_choice(&values, key) {
                text.push_str("  [current]");
            }
            ListRow {
                key: key.into(),
                text,
                data: RowData::Theme,
            }
        })
        .collect()
}

impl SystemUiState {
    pub(crate) fn appearance_picker(config: &Config) -> Self {
        let rows = catalog(config);
        let selected = rows
            .iter()
            .position(|row| row.key == config.ui_theme())
            .unwrap_or(0);
        Self::ListPanel {
            list_scroll: None,
            kind: ListKind::Appearance {
                visible_rows: 12,
                focus: None,
            },
            source_rows: Some(rows.clone().into()),
            rows,
            row_icons: Vec::new(),
            selected,
            message: config.appearance_persistence_label().into(),
            prompt: None,
            query: String::new(),
            empty: "No matching settings · Ctrl+U clears the search".into(),
        }
    }

    pub(crate) fn is_appearance_picker(&self) -> bool {
        matches!(
            self,
            Self::ListPanel {
                kind: ListKind::Appearance { .. },
                ..
            }
        )
    }

    pub(crate) fn preview_focus(&self) -> Option<PreviewAction> {
        match self {
            Self::ListPanel {
                kind: ListKind::Appearance { focus, .. },
                ..
            } => *focus,
            _ => None,
        }
    }

    /// Keep the filtered row and scroll offset intact when moving to the footer.
    pub(crate) fn set_preview_focus(&mut self, next: Option<PreviewAction>) -> bool {
        if let Self::ListPanel {
            kind: ListKind::Appearance { focus, .. },
            ..
        } = self
            && *focus != next
        {
            *focus = next;
            return true;
        }
        false
    }

    /// Reserve the title, search, status and full decision row before
    /// deciding how many entries fit. Previewing a font can change the limit.
    pub(crate) fn set_appearance_height_budget(&mut self, height: f32, font: f32) {
        let Self::ListPanel {
            kind: ListKind::Appearance { visible_rows, .. },
            ..
        } = self
        else {
            return;
        };
        *visible_rows =
            crate::backend::compositor_common::system_ui_panel::ListBands::preview_capacity(
                height, font,
            );
    }

    pub(crate) fn matches_appearance_query(query: &str) -> bool {
        !query.is_empty()
            && (KNOWN_UI_THEMES
                .iter()
                .any(|&key| matches_filter(key, key, query))
                || PRESETS
                    .iter()
                    .any(|&(key, label)| matches_filter(key, label, query)))
    }

    /// The launcher already parsed and bounded the explicit settings query.
    pub(crate) fn prefill_appearance_query(&mut self, needle: &str) {
        if let Self::ListPanel {
            kind: ListKind::Appearance { .. },
            query,
            ..
        } = self
            && Self::matches_appearance_query(needle)
        {
            *query = needle.chars().take(super::MAX_SHELL_QUERY_CHARS).collect();
            self.refresh_matches();
        }
    }

    /// Badges update in the full catalog and the current results together.
    /// Rebuilding for a preview must not change the selected action or the
    /// pointer's scroll position.
    pub(crate) fn refresh_appearance(&mut self, config: &Config, status: &str) {
        if let Self::ListPanel {
            kind: ListKind::Appearance { .. },
            source_rows,
            message,
            ..
        } = self
        {
            *source_rows = Some(catalog(config).into());
            *message = status.to_owned();
            self.filter_appearance();
        }
    }

    pub(super) fn filter_appearance(&mut self) {
        let Self::ListPanel {
            kind: ListKind::Appearance { .. },
            rows,
            selected,
            source_rows: Some(source),
            query,
            ..
        } = self
        else {
            return;
        };
        let previous = rows.get(*selected).map(|row| row.key.clone());
        let query = query.to_lowercase();
        rows.clear();
        for row in source.iter() {
            if matches_filter(&row.key, &row.text, &query) {
                rows.push(row.clone());
            }
        }
        *selected = previous
            .and_then(|key| rows.iter().position(|row| row.key == key))
            .unwrap_or(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::theme_preview::changes_for_choice;

    fn type_query(panel: &mut SystemUiState, query: &str) {
        for ch in query.chars() {
            panel.push_char(ch);
        }
    }

    #[test]
    fn appearance_filters_by_all_terms_and_restores_the_same_selected_key() {
        let mut panel = SystemUiState::appearance_picker(&Config::default());
        assert_eq!(panel.search_query(), Some(""));
        type_query(&mut panel, "动画");
        assert_eq!(panel.selected_appearance_choice(), Some("@motion:reduced"));
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 2);
        panel.select_visible_row(1).unwrap();
        panel.clear_search_query();
        assert_eq!(panel.selected_appearance_choice(), Some("@motion:normal"));
        assert_eq!(
            panel.overlay_parts().scroll.unwrap().total,
            KNOWN_UI_THEMES.len() + PRESETS.len()
        );
        type_query(&mut panel, "FONT 14");
        assert_eq!(panel.selected_appearance_choice(), Some("@font:14"));
        panel.backspace();
        assert_eq!(panel.selected_appearance_choice(), Some("@font:14"));
        panel.clear_search_query();
        type_query(&mut panel, "深色 玻璃");
        assert_eq!(panel.selected_theme(), Some("glass-dark"));
        assert_eq!(panel.visible_row_target(0), Some(0));
        assert_eq!(panel.visible_row_target(1), None);
    }

    #[test]
    fn appearance_page_keys_use_the_same_capacity_as_the_visible_list() {
        let mut panel = SystemUiState::appearance_picker(&Config::default());
        panel.set_appearance_height_budget(900.0, 18.0);
        assert_eq!(panel.overlay_parts().scroll.unwrap().visible, 12);
        panel.set_appearance_height_budget(420.0, 32.0);
        let page = panel.overlay_parts().scroll.unwrap().visible;
        assert!((1..12).contains(&page));
        panel.jump_selection(false);
        assert!(panel.page_selection(1));
        let selected = panel.overlay_parts().selected.unwrap();
        assert_eq!(panel.visible_row_target(selected), Some(page));
        assert_eq!(panel.visible_row_target(page), None);
        panel.jump_selection(true);
        assert_eq!(panel.selected_appearance_choice(), Some("@cancel"));
        panel.set_appearance_height_budget(120.0, 32.0);
        assert_eq!(panel.overlay_parts().scroll.unwrap().visible, 1);
        assert!(panel.page_selection(-1));
        assert_eq!(panel.selected_appearance_choice(), Some("@keep"));
    }

    #[test]
    fn appearance_deep_links_reuse_the_filter_and_ignore_unrelated_hub_terms() {
        let mut panel = SystemUiState::appearance_picker(&Config::default());
        panel.prefill_appearance_query("字体 18");
        assert_eq!(panel.search_query(), Some("字体 18"));
        assert_eq!(panel.selected_appearance_choice(), Some("@font:18"));
        assert_eq!(panel.overlay_parts().scroll.unwrap().total, 1);
        panel.clear_search_query();
        panel.prefill_appearance_query("appearance");
        assert_eq!(panel.search_query(), Some(""));
        panel.prefill_appearance_query("glass dark");
        assert_eq!(panel.selected_theme(), Some("glass-dark"));
        assert!(panel.overlay_parts().hint.contains("Enter saves"));
    }

    #[test]
    fn appearance_empty_results_and_status_are_never_action_targets() {
        let mut panel = SystemUiState::appearance_picker(&Config::default());
        type_query(&mut panel, "nothing-here");
        let parts = panel.overlay_parts();
        assert!(parts.items[0].contains("No matching settings"));
        assert_eq!(parts.query.as_deref(), Some("nothing-here"));
        assert!(parts.scroll.is_none() && parts.selected.is_none());
        for i in 0..parts.items.len() {
            assert_eq!(panel.select_visible_row(i), None);
        }
        panel.move_selection(1);
        assert_eq!(panel.selected_appearance_choice(), None);
        panel.clear_search_query();
        type_query(&mut panel, &"字".repeat(300));
        assert_eq!(
            panel.search_query().unwrap().chars().count(),
            super::super::MAX_SHELL_QUERY_CHARS
        );
    }

    #[test]
    fn appearance_preview_updates_the_filtered_and_unfiltered_badges() {
        let mut config = Config::default();
        let mut panel = SystemUiState::appearance_picker(&config);
        type_query(&mut panel, "density");
        panel.select_visible_row(2).unwrap();
        config
            .set_values(&changes_for_choice("@density:spacious").unwrap())
            .unwrap();
        panel.refresh_appearance(&config, "Preview");
        assert_eq!(
            panel.selected_appearance_choice(),
            Some("@density:spacious")
        );
        assert!(panel.overlay_parts().items[2].contains("[current]"));
        panel.clear_search_query();
        let parts = panel.overlay_parts();
        assert!(parts.items[parts.selected.unwrap()].contains("[current]"));
        type_query(&mut panel, "compact 密度");
        assert_eq!(panel.selected_appearance_choice(), Some("@density:compact"));
        assert!(!panel.overlay_parts().items[0].contains("[current]"));
    }
}
