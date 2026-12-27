//! Unified Ctrl+K command palette for actions, places, bookmarks, and open tabs.
#[cfg(all(test, target_os = "linux"))]
mod acceptance;
mod catalog;
mod context;
mod labels;
mod places;
use crate::gtk_bookmarks::BookmarkTarget;
use crate::{Shared, browser_chrome, language::Language, tab_strip};
use catalog::{STATIC_COMMANDS, StaticCommand};
use context::Scope;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{path::PathBuf, rc::Rc};

#[derive(Clone)]
enum CommandTarget {
    Action {
        name: &'static str,
        parameter: Option<glib::Variant>,
    },
    Navigate(BookmarkTarget),
}

#[derive(Clone)]
struct CommandEntry {
    title: String,
    subtitle: Option<String>,
    category: &'static str,
    icon: &'static str,
    shortcut: Option<String>,
    keywords: String,
    target: CommandTarget,
}

/// Fuzzy multi-token matcher: every whitespace-separated token must match.
/// Prefers exact prefix > contiguous substring > ordered subsequence.
#[cfg(test)]
fn score_match(query: &str, title: &str, keywords: &str) -> Option<u32> {
    let lower = query.to_lowercase();
    let terms = lower.split_whitespace().collect::<Vec<_>>();
    score_terms(&terms, title, keywords)
}

fn score_terms(terms: &[&str], title: &str, keywords: &str) -> Option<u32> {
    if terms.is_empty() {
        return Some(100);
    }
    let title_lower = title.to_lowercase();
    let haystack = format!("{title_lower} {}", keywords.to_lowercase());
    let mut total = 0u32;
    for &token in terms {
        let token_score = if title_lower.starts_with(token) {
            400
        } else if title_lower.contains(token) {
            280
        } else if haystack.contains(token) {
            180
        } else if let Some(gap_penalty) = subsequence_penalty(token, &title_lower) {
            120u32.saturating_sub(gap_penalty)
        } else {
            let gap_penalty = subsequence_penalty(token, &haystack)?;
            70u32.saturating_sub(gap_penalty)
        };
        total = total.saturating_add(token_score);
    }
    Some(total)
}

fn subsequence_penalty(needle: &str, haystack: &str) -> Option<u32> {
    let mut chars = needle.chars();
    let mut wanted = chars.next()?;
    let mut matched_span = 0u32;
    let mut started = false;
    for ch in haystack.chars() {
        if started {
            matched_span = matched_span.saturating_add(1);
        }
        if ch == wanted {
            started = true;
            if let Some(next) = chars.next() {
                wanted = next;
            } else {
                return Some(matched_span.min(60));
            }
        }
    }
    None
}

fn build_catalog(
    state: &Shared,
    places: &[(&'static str, PathBuf)],
    knowledge: &Rc<crate::knowledge_ui::View>,
    window: &gtk::ApplicationWindow,
    lang: Language,
    scope: Scope,
) -> Vec<CommandEntry> {
    let mut entries = Vec::with_capacity(STATIC_COMMANDS.len() + places.len() + 32);
    if scope == Scope::Knowledge {
        for (doc_id, path) in knowledge.quick_open_documents(64) {
            let display = jwm_file_core::display_native_name(path.as_os_str());
            let name = path
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_else(|| display.clone());
            entries.push(CommandEntry {
                title: match lang {
                    Language::Chinese => format!("打开资料：{name}"),
                    Language::English => format!("Open document {name}"),
                },
                subtitle: Some(display.clone()),
                category: "知识库",
                icon: "text-x-generic-symbolic",
                shortcut: None,
                keywords: format!(
                    "knowledge open quick switch doc note pdf 知识库 打开 资料 {name} {display}"
                ),
                target: CommandTarget::Action {
                    name: "win.knowledge-open-doc",
                    parameter: Some(doc_id.to_variant()),
                },
            });
        }
    }
    let app = window
        .application()
        .expect("Files window must belong to its application");
    for cmd in STATIC_COMMANDS {
        if !scope.supports(cmd.action) {
            continue;
        }
        let Some(name) = cmd.action.strip_prefix("win.") else {
            continue;
        };
        if !window
            .lookup_action(name)
            .is_some_and(|action| action.is_enabled())
        {
            continue;
        }
        let title = lang.text(cmd.title, cmd.english);
        let alias = lang.text(cmd.english, cmd.title);
        let category = labels::category(cmd.category, Language::English);
        entries.push(CommandEntry {
            title: title.into(),
            subtitle: None,
            category: cmd.category,
            icon: cmd.icon,
            shortcut: scope.shortcut(cmd, &app),
            keywords: format!("{} {category} {alias} {}", cmd.category, cmd.keywords),
            target: CommandTarget::Action {
                name: cmd.action,
                parameter: None,
            },
        });
    }

    // Add open tabs for instant jumping.
    let tab_labels = {
        let browser = state.borrow();
        let tabs = &browser.tabs;
        tab_strip::describe_tabs(tabs.iter().map(|(id, path)| {
            (
                id,
                path,
                tabs.tab(id)
                    .and_then(|tab| tab.remote.as_ref())
                    .map(|remote| remote.location()),
            )
        }))
    };
    if tab_labels.len() > 1 {
        for tab in tab_labels {
            entries.push(CommandEntry {
                title: match lang {
                    Language::Chinese => format!("切换到标签页：{}", tab.title),
                    Language::English => format!("Switch to tab {}", tab.title),
                },
                subtitle: Some(tab.location.clone()),
                category: "标签页",
                icon: "folder-symbolic",
                shortcut: None,
                keywords: format!("tab switch 标签页 {} {}", tab.title, tab.location),
                target: CommandTarget::Action {
                    name: "win.activate-tab",
                    parameter: Some(tab.id.action_parameter().to_variant()),
                },
            });
        }
    }

    // Add standard places for instant navigation.
    for (name, path) in places {
        let display = jwm_file_core::display_native_name(path.as_os_str());
        entries.push(CommandEntry {
            title: match lang {
                Language::Chinese => format!("前往：{name}"),
                Language::English => format!("Go to {}", labels::place(name, lang)),
            },
            subtitle: Some(display.clone()),
            category: "位置",
            icon: match *name {
                "主目录" => "user-home-symbolic",
                "桌面" => "user-desktop-symbolic",
                "文档" => "folder-documents-symbolic",
                "下载" => "folder-download-symbolic",
                "图片" => "folder-pictures-symbolic",
                "音乐" => "folder-music-symbolic",
                "视频" => "folder-videos-symbolic",
                _ => "folder-symbolic",
            },
            shortcut: None,
            keywords: format!(
                "goto place folder 前往 位置 {name} {} {display}",
                labels::place(name, Language::English)
            ),
            target: CommandTarget::Navigate(BookmarkTarget::Native(path.clone())),
        });
    }

    // Add recent visited directories from current tab's navigation history.
    let history_paths: Vec<PathBuf> = {
        let browser = state.borrow();
        let current = browser.path().to_path_buf();
        let mut seen = std::collections::HashSet::new();
        seen.insert(current);
        browser
            .tabs
            .active()
            .navigation
            .visits()
            .filter(|(_, path, is_current)| !is_current && seen.insert(path.to_path_buf()))
            .map(|(_, path, _)| path.to_path_buf())
            .collect()
    };
    for path in history_paths.into_iter().rev().take(12) {
        let display = jwm_file_core::display_native_name(path.as_os_str());
        let name = path
            .file_name()
            .map(jwm_file_core::display_native_name)
            .unwrap_or_else(|| display.clone());
        entries.push(CommandEntry {
            title: match lang {
                Language::Chinese => format!("最近访问：{name}"),
                Language::English => format!("Recently visited {name}"),
            },
            subtitle: Some(display.clone()),
            category: "历史",
            icon: "document-open-recent-symbolic",
            shortcut: None,
            keywords: format!("history recent back 历史 最近 访问 {name} {display}"),
            target: CommandTarget::Navigate(BookmarkTarget::Native(path)),
        });
    }

    if scope == Scope::Local {
        // Add quick color tag commands
        for color in crate::file_tags::TagColor::ALL {
            entries.push(CommandEntry {
                title: match lang {
                    Language::Chinese => format!("颜色标签：标记 / 取消「{}」", color.label()),
                    Language::English => format!("Toggle {} tag", color.label_in(lang)),
                },
                subtitle: Some(
                    lang.text(
                        "对当前选中项目切换颜色标签",
                        "Apply or remove the tag on selected items",
                    )
                    .into(),
                ),
                category: "标签",
                icon: "starred-symbolic",
                shortcut: None,
                keywords: format!(
                    "tag color label 颜色 标签 {} {} {}",
                    color.label_in(Language::English),
                    color.key(),
                    color.label()
                ),
                target: CommandTarget::Action {
                    name: "win.toggle-tag",
                    parameter: Some(color.key().to_variant()),
                },
            });
        }
    }

    // Add UI Density & Color Scheme appearance commands
    for (_, key, label) in crate::browser_chrome::UiDensity::ALL {
        entries.push(CommandEntry {
            title: match lang {
                Language::Chinese => format!("界面密度：{label}"),
                Language::English => format!("Use {key} spacing"),
            },
            subtitle: Some(
                lang.text(
                    "实时调整列表行高、网格间距与工具栏节奏",
                    "Change list, grid and toolbar spacing",
                )
                .into(),
            ),
            category: "外观",
            icon: "view-list-symbolic",
            shortcut: None,
            keywords: format!("density layout spacing ui 密度 布局 间距 {key} {label}"),
            target: CommandTarget::Action {
                name: "win.ui-density",
                parameter: Some(key.to_variant()),
            },
        });
    }
    for (_, key, label) in crate::browser_chrome::ColorScheme::ALL {
        entries.push(CommandEntry {
            title: match lang {
                Language::Chinese => format!("外观主题：{label}"),
                Language::English => format!("Use {key} theme"),
            },
            subtitle: Some(
                lang.text(
                    "在系统自适应、浅色与深色界面之间即时切换",
                    "Switch between system, light and dark themes",
                )
                .into(),
            ),
            category: "外观",
            icon: "weather-clear-night-symbolic",
            shortcut: None,
            keywords: format!(
                "theme color scheme dark light system 主题 外观 深色 浅色 系统 {key} {label}"
            ),
            target: CommandTarget::Action {
                name: "win.color-scheme",
                parameter: Some(key.to_variant()),
            },
        });
    }

    entries
}

fn category_css_class(category: &str) -> &'static str {
    match category {
        "工具" | "知识库" => "jwm-cat-tools",
        "视图" => "jwm-cat-view",
        "查找" => "jwm-cat-find",
        "文件" => "jwm-cat-file",
        "操作" => "jwm-cat-action",
        "外观" => "jwm-cat-appearance",
        "标签" => "jwm-cat-tag",
        _ => "jwm-cat-nav",
    }
}

fn matching_entries(catalog: &[CommandEntry], query: &str) -> Vec<usize> {
    let query: String = query
        .trim()
        .chars()
        .take(256)
        .flat_map(char::to_lowercase)
        .collect();
    if query.is_empty() {
        return (0..catalog.len()).collect();
    }
    let shortcut_query = context::chord(&query);
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut scored: Vec<_> = catalog
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let score = if entry
                .shortcut
                .as_deref()
                .is_some_and(|shortcut| shortcut.eq_ignore_ascii_case(&shortcut_query))
            {
                u32::MAX
            } else {
                score_terms(&terms, &entry.title, &entry.keywords)?
            };
            Some((std::cmp::Reverse(score), index))
        })
        .collect();
    scored.sort_unstable();
    scored.into_iter().map(|(_, index)| index).collect()
}

fn show(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    places: &Rc<Vec<(&'static str, PathBuf)>>,
    knowledge: &Rc<crate::knowledge_ui::View>,
    navigate: &Rc<dyn Fn(BookmarkTarget)>,
    lang: Language,
) -> gtk::Window {
    let dialog = gtk::Window::builder()
        .title(lang.text("JWM Files · 命令面板", "JWM Files · Command Palette"))
        .transient_for(parent)
        .modal(false)
        .destroy_with_parent(true)
        .default_width(580)
        .default_height(440)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.set_widget_name("jwm-files-command-palette");

    let scope = Scope::current(state);
    let catalog = build_catalog(state, places, knowledge, parent, lang, scope);
    let parent = parent.downgrade();
    let navigate = navigate.clone();
    let state = Rc::downgrade(state);
    let (palette, updates) = jwm_content_ui::Palette::with_updates(
        &dialog,
        labels::labels(lang, scope == Scope::Knowledge),
        catalog,
        matching_entries,
        move |entry| jwm_content_ui::Row {
            title: &entry.title,
            subtitle: entry.subtitle.as_deref(),
            icon: Some(entry.icon),
            badge: Some((
                labels::category(entry.category, lang),
                category_css_class(entry.category),
            )),
            shortcut: entry.shortcut.as_deref(),
        },
        move |entry| {
            let Some(parent) = parent.upgrade() else {
                return;
            };
            // The palette is nonmodal. A command shown for another mode
            // must not operate on a hidden selection after a view switch.
            if !state
                .upgrade()
                .is_some_and(|current| Scope::current(&current) == scope)
            {
                return;
            }
            match &entry.target {
                CommandTarget::Action { name, parameter } => {
                    let _ = WidgetExt::activate_action(&parent, name, parameter.as_ref());
                }
                CommandTarget::Navigate(path) => navigate(path.clone()),
            }
        },
    );
    palette.search.set_widget_name("jwm-files-palette-search");
    palette.list.set_widget_name("jwm-files-palette-list");
    dialog.set_child(Some(&palette.root));
    dialog.present();
    palette.search.grab_focus();
    places::append_bookmarks(&dialog, places, updates, lang);
    dialog
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    places: Rc<Vec<(&'static str, PathBuf)>>,
    knowledge: Rc<crate::knowledge_ui::View>,
    lang: Language,
    navigate: impl Fn(BookmarkTarget) + 'static,
) {
    let action = gio::SimpleAction::new("command-palette", None);
    let weak_window = window.downgrade();
    let state = state.clone();
    let navigate: Rc<dyn Fn(BookmarkTarget)> = Rc::new(navigate);
    let active = glib::WeakRef::<gtk::Window>::new();
    action.connect_activate(move |_, _| {
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        if let Some(window) = weak_window.upgrade() {
            let panel = show(&window, &state, &places, &knowledge, &navigate, lang);
            active.set(Some(&panel));
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.command-palette", &["<Control>k"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matcher_ranks_prefix_above_substring_and_subsequence() {
        let prefix = score_match("批量", "批量重命名", "batch rename").unwrap();
        let substring = score_match("重命名", "批量重命名", "batch rename").unwrap();
        let keyword = score_match("regex", "批量重命名", "batch rename regex").unwrap();
        let subseq = score_match("批名", "批量重命名", "batch rename").unwrap();
        assert!(prefix > substring);
        assert!(substring > keyword);
        assert!(keyword > subseq);
        assert!(score_match("不存在命令", "批量重命名", "batch rename").is_none());
    }

    #[test]
    fn exact_shortcut_finds_the_same_target_as_the_localized_title() {
        let entries = [("Alt+P shortcuts", None), ("预览与详情侧栏", Some("Alt+P"))].map(
            |(title, shortcut)| CommandEntry {
                title: title.into(),
                subtitle: None,
                category: "视图",
                icon: "document-properties-symbolic",
                shortcut: shortcut.map(str::to_string),
                keywords: "view".into(),
                target: CommandTarget::Navigate(BookmarkTarget::Native(PathBuf::from("test"))),
            },
        );
        assert_eq!(matching_entries(&entries, "  alt+p "), [1, 0]);
        assert_eq!(matching_entries(&entries, "侧栏"), [1]);
        assert_eq!(matching_entries(&entries, ""), [0, 1]);
    }

    #[test]
    fn multi_token_query_requires_all_terms() {
        assert!(score_match("batch regex", "批量重命名", "batch rename regex").is_some());
        assert!(score_match("batch missing", "批量重命名", "batch rename regex").is_none());
        assert_eq!(score_match("   ", "任何标题", ""), Some(100));
    }
}
