//! Unified Ctrl+K command palette for actions, places, bookmarks, and open tabs.
use crate::{Shared, browser_chrome, tab_strip};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

const TITLE: &str = "JWM Files · 命令面板";

#[derive(Clone)]
enum CommandTarget {
    Action {
        name: &'static str,
        parameter: Option<glib::Variant>,
    },
    Navigate(PathBuf),
}

#[derive(Clone)]
struct CommandEntry {
    title: String,
    subtitle: Option<String>,
    category: &'static str,
    icon: &'static str,
    shortcut: Option<&'static str>,
    keywords: String,
    target: CommandTarget,
}

struct StaticCommand {
    title: &'static str,
    category: &'static str,
    icon: &'static str,
    shortcut: Option<&'static str>,
    keywords: &'static str,
    action: &'static str,
}

const STATIC_COMMANDS: &[StaticCommand] = &[
    StaticCommand {
        title: "目录空间分析（按大小与类型统计）",
        category: "工具",
        icon: "drive-harddisk-symbolic",
        shortcut: Some("Alt+U"),
        keywords: "space disk usage analyzer size treemap 空间 分析 占用 大小",
        action: "win.space-analyzer",
    },
    StaticCommand {
        title: "查找重复文件（只读 SHA-256 校验）",
        category: "工具",
        icon: "edit-find-replace-symbolic",
        shortcut: Some("Alt+D"),
        keywords: "duplicate dedup sha256 finder 重复 文件 去重 查重",
        action: "win.find-duplicates",
    },
    StaticCommand {
        title: "预览与详情侧栏",
        category: "视图",
        icon: "document-properties-symbolic",
        shortcut: Some("Alt+P"),
        keywords: "inspector preview sidebar detail metadata 预览 检查器 详情 侧栏",
        action: "win.toggle-inspector",
    },
    StaticCommand {
        title: "目录对照 / 双栏模式",
        category: "视图",
        icon: "view-dual-symbolic",
        shortcut: Some("F3"),
        keywords: "dual pane split compare comparison 双栏 对照 分屏",
        action: "win.comparison-pane",
    },
    StaticCommand {
        title: "在当前目录查找与过滤",
        category: "查找",
        icon: "edit-find-symbolic",
        shortcut: Some("Ctrl+F"),
        keywords: "find filter search folder size modified tag 查找 过滤 筛选 大小 修改时间 颜色标签",
        action: "win.find-in-folder",
    },
    StaticCommand {
        title: "递归查找子目录文件名",
        category: "查找",
        icon: "system-search-symbolic",
        shortcut: Some("Ctrl+Shift+F"),
        keywords: "recursive index search subdirectories size modified tags 子目录 递归 搜索 大小 修改时间 颜色标签",
        action: "win.search-subdirectories",
    },
    StaticCommand {
        title: "搜索文件内容",
        category: "查找",
        icon: "edit-find-replace-symbolic",
        shortcut: None,
        keywords: "content fulltext grep 正文 内容 搜索",
        action: "win.content-search",
    },
    StaticCommand {
        title: "快速预览选中项",
        category: "文件",
        icon: "view-reveal-symbolic",
        shortcut: Some("Space"),
        keywords: "quick look preview 预览 空格",
        action: "win.quick-preview",
    },
    StaticCommand {
        title: "查看属性、权限与 SHA-256",
        category: "文件",
        icon: "dialog-information-symbolic",
        shortcut: Some("Alt+Enter"),
        keywords: "properties permissions chmod sha256 hash checksum 属性 权限 校验",
        action: "win.item-properties",
    },
    StaticCommand {
        title: "新建文件夹",
        category: "文件",
        icon: "folder-new-symbolic",
        shortcut: Some("Ctrl+Shift+N"),
        keywords: "mkdir new folder directory 新建 文件夹 目录",
        action: "win.new-folder",
    },
    StaticCommand {
        title: "新建空文件",
        category: "文件",
        icon: "document-new-symbolic",
        shortcut: Some("Ctrl+Alt+N"),
        keywords: "touch new file 新建 文件",
        action: "win.new-file",
    },
    StaticCommand {
        title: "新建符号链接",
        category: "文件",
        icon: "insert-link-symbolic",
        shortcut: None,
        keywords: "symlink link 软链接 符号链接",
        action: "win.new-symlink",
    },
    StaticCommand {
        title: "重命名选中项目",
        category: "文件",
        icon: "document-edit-symbolic",
        shortcut: Some("F2"),
        keywords: "rename 改名 重命名",
        action: "win.rename",
    },
    StaticCommand {
        title: "批量重命名（支持正则/大小写/日期）",
        category: "文件",
        icon: "edit-find-replace-symbolic",
        shortcut: None,
        keywords: "batch rename regex case date numbering 批量 重命名 正则 编号 日期",
        action: "win.batch-rename",
    },
    StaticCommand {
        title: "撤销文件操作",
        category: "操作",
        icon: "edit-undo-symbolic",
        shortcut: Some("Ctrl+Z"),
        keywords: "undo 撤销 还原",
        action: "win.undo",
    },
    StaticCommand {
        title: "重做文件操作",
        category: "操作",
        icon: "edit-redo-symbolic",
        shortcut: Some("Ctrl+Shift+Z"),
        keywords: "redo 重做",
        action: "win.redo",
    },
    StaticCommand {
        title: "复制选中项目",
        category: "文件",
        icon: "edit-copy-symbolic",
        shortcut: Some("Ctrl+C"),
        keywords: "copy 复制",
        action: "win.copy-file",
    },
    StaticCommand {
        title: "剪切选中项目",
        category: "文件",
        icon: "edit-cut-symbolic",
        shortcut: Some("Ctrl+X"),
        keywords: "cut move 剪切 移动",
        action: "win.cut-file",
    },
    StaticCommand {
        title: "粘贴到当前目录",
        category: "文件",
        icon: "edit-paste-symbolic",
        shortcut: Some("Ctrl+V"),
        keywords: "paste 粘贴",
        action: "win.paste-file",
    },
    StaticCommand {
        title: "粘贴为不覆盖副本",
        category: "文件",
        icon: "edit-paste-symbolic",
        shortcut: Some("Ctrl+Shift+V"),
        keywords: "paste copy keep both 粘贴 副本",
        action: "win.paste-as-copy",
    },
    StaticCommand {
        title: "在当前目录创建副本",
        category: "文件",
        icon: "edit-copy-symbolic",
        shortcut: Some("Ctrl+Shift+D"),
        keywords: "duplicate clone 副本 复制",
        action: "win.duplicate-file",
    },
    StaticCommand {
        title: "复制完整路径",
        category: "文件",
        icon: "edit-copy-symbolic",
        shortcut: Some("Ctrl+Shift+C"),
        keywords: "copy path clipboard 路径 剪贴板",
        action: "win.copy-item-path",
    },
    StaticCommand {
        title: "移到回收站",
        category: "文件",
        icon: "user-trash-symbolic",
        shortcut: Some("Delete"),
        keywords: "trash delete remove 删除 回收站",
        action: "win.move-to-home-trash",
    },
    StaticCommand {
        title: "选择打开方式",
        category: "文件",
        icon: "application-x-executable-symbolic",
        shortcut: Some("Ctrl+Alt+O"),
        keywords: "open with app 打开方式 应用",
        action: "win.open-with",
    },
    StaticCommand {
        title: "切换到列表视图",
        category: "视图",
        icon: "view-list-symbolic",
        shortcut: Some("Ctrl+1"),
        keywords: "list view 列表 视图",
        action: "win.show-list",
    },
    StaticCommand {
        title: "切换到图标网格视图",
        category: "视图",
        icon: "view-grid-symbolic",
        shortcut: Some("Ctrl+2"),
        keywords: "grid icon view 图标 网格 视图",
        action: "win.show-grid",
    },
    StaticCommand {
        title: "显示 / 隐藏大小和修改时间列",
        category: "视图",
        icon: "view-list-symbolic",
        shortcut: None,
        keywords: "details columns size time 详情 列 大小 时间",
        action: "win.listing-details",
    },
    StaticCommand {
        title: "显示 / 隐藏隐藏文件",
        category: "视图",
        icon: "view-reveal-symbolic",
        shortcut: Some("Ctrl+H"),
        keywords: "hidden dotfiles 隐藏文件",
        action: "win.show-hidden",
    },
    StaticCommand {
        title: "显示 / 隐藏左侧边栏",
        category: "视图",
        icon: "sidebar-show-symbolic",
        shortcut: Some("F9"),
        keywords: "sidebar 侧栏 边栏",
        action: "win.show-sidebar",
    },
    StaticCommand {
        title: "放大图标",
        category: "视图",
        icon: "zoom-in-symbolic",
        shortcut: Some("Ctrl+="),
        keywords: "zoom in larger 放大 缩放",
        action: "win.zoom-in",
    },
    StaticCommand {
        title: "缩小图标",
        category: "视图",
        icon: "zoom-out-symbolic",
        shortcut: Some("Ctrl+-"),
        keywords: "zoom out smaller 缩小 缩放",
        action: "win.zoom-out",
    },
    StaticCommand {
        title: "重置图标大小",
        category: "视图",
        icon: "zoom-original-symbolic",
        shortcut: Some("Ctrl+0"),
        keywords: "zoom reset 100 重置 缩放",
        action: "win.zoom-reset",
    },
    StaticCommand {
        title: "切换到知识库工作区",
        category: "工具",
        icon: "accessories-dictionary-symbolic",
        shortcut: Some("Alt+K"),
        keywords: "knowledge notes pdf reader 知识库 笔记 阅读",
        action: "win.knowledge",
    },
    StaticCommand {
        title: "返回文件浏览视图",
        category: "工具",
        icon: "folder-symbolic",
        shortcut: Some("Alt+K"),
        keywords: "files browser return back 文件 浏览 返回",
        action: "win.files-mode",
    },
    StaticCommand {
        title: "知识库：切换专注阅读模式（Zen）",
        category: "知识库",
        icon: "view-fullscreen-symbolic",
        shortcut: Some("Alt+Z"),
        keywords: "knowledge zen focus reader fullscreen 知识库 专注 全屏 阅读",
        action: "win.knowledge-zen",
    },
    StaticCommand {
        title: "知识库：显示 / 隐藏左侧导航栏",
        category: "知识库",
        icon: "sidebar-show-symbolic",
        shortcut: Some("F9"),
        keywords: "knowledge sidebar nav panel 知识库 侧栏 导航",
        action: "win.knowledge-sidebar",
    },
    StaticCommand {
        title: "知识库：聚焦搜索与筛选",
        category: "知识库",
        icon: "edit-find-symbolic",
        shortcut: Some("Ctrl+F"),
        keywords: "knowledge search query facet 知识库 搜索 查找 筛选",
        action: "win.knowledge-focus-search",
    },
    StaticCommand {
        title: "知识库：切换已收藏 / 来源文件视图",
        category: "知识库",
        icon: "view-dual-symbolic",
        shortcut: Some("Alt+M"),
        keywords: "knowledge collected browse source toggle 知识库 收藏 来源 文件 切换",
        action: "win.knowledge-toggle-browse",
    },
    StaticCommand {
        title: "知识库：上一份资料",
        category: "知识库",
        icon: "go-previous-symbolic",
        shortcut: Some("Alt+["),
        keywords: "knowledge previous prev doc file 知识库 上一份 资料",
        action: "win.knowledge-prev-doc",
    },
    StaticCommand {
        title: "知识库：下一份资料",
        category: "知识库",
        icon: "go-next-symbolic",
        shortcut: Some("Alt+]"),
        keywords: "knowledge next doc file 知识库 下一份 资料",
        action: "win.knowledge-next-doc",
    },
    StaticCommand {
        title: "知识库：保存当前选区摘录",
        category: "知识库",
        icon: "bookmark-new-symbolic",
        shortcut: Some("Ctrl+Shift+E"),
        keywords: "knowledge excerpt highlight quote capture 知识库 摘录 高亮 引用",
        action: "win.knowledge-capture-excerpt",
    },
    StaticCommand {
        title: "知识库：从资料问答（AI 核对引用）",
        category: "知识库",
        icon: "system-search-symbolic",
        shortcut: None,
        keywords: "knowledge ai qa answer rag citation 知识库 问答 回答 引用",
        action: "win.knowledge-ask-ai",
    },
    StaticCommand {
        title: "知识库：更新当前来源正文索引",
        category: "知识库",
        icon: "view-refresh-symbolic",
        shortcut: None,
        keywords: "knowledge index rebuild refresh 知识库 索引 重建 更新",
        action: "win.knowledge-rebuild-index",
    },
    StaticCommand {
        title: "知识库：查看全文历史记录",
        category: "知识库",
        icon: "document-open-recent-symbolic",
        shortcut: None,
        keywords: "knowledge history timeline 知识库 历史 记录",
        action: "win.knowledge-history",
    },
    StaticCommand {
        title: "知识库：打开知识图谱（双链与标签关系）",
        category: "知识库",
        icon: "network-workgroup-symbolic",
        shortcut: Some("Alt+G"),
        keywords: "knowledge graph wikilink backlink network 知识库 图谱 双链 关系 网络",
        action: "win.knowledge-graph",
    },
    StaticCommand {
        title: "知识库：本地 AI 与 Ollama 模型设置",
        category: "知识库",
        icon: "preferences-system-symbolic",
        shortcut: None,
        keywords: "knowledge ai ollama model embedding llm settings 知识库 模型 设置 语义 向量",
        action: "win.knowledge-ai-settings",
    },
    StaticCommand {
        title: "在当前目录打开终端",
        category: "工具",
        icon: "utilities-terminal-symbolic",
        shortcut: Some("Ctrl+Shift+Enter"),
        keywords: "terminal shell bash 终端 命令行",
        action: "win.folder-terminal",
    },
    StaticCommand {
        title: "编辑路径或远程地址（SSH / Docker）",
        category: "导航",
        icon: "document-edit-symbolic",
        shortcut: Some("Ctrl+L"),
        keywords: "location address path ssh docker 路径 地址 远程",
        action: "win.location",
    },
    StaticCommand {
        title: "将当前文件夹加入书签",
        category: "导航",
        icon: "bookmark-new-symbolic",
        shortcut: Some("Ctrl+D"),
        keywords: "bookmark favorite star 书签 收藏",
        action: "win.bookmark-current-folder",
    },
    StaticCommand {
        title: "刷新当前目录",
        category: "导航",
        icon: "view-refresh-symbolic",
        shortcut: Some("F5"),
        keywords: "refresh reload 刷新 重载",
        action: "win.refresh",
    },
    StaticCommand {
        title: "新建标签页",
        category: "标签页",
        icon: "tab-new-symbolic",
        shortcut: Some("Ctrl+T"),
        keywords: "new tab 新建 标签页",
        action: "win.new-tab",
    },
    StaticCommand {
        title: "关闭当前标签页",
        category: "标签页",
        icon: "window-close-symbolic",
        shortcut: Some("Ctrl+W"),
        keywords: "close tab 关闭 标签页",
        action: "win.close-tab",
    },
    StaticCommand {
        title: "固定 / 取消固定当前标签页",
        category: "标签页",
        icon: "view-pin-symbolic",
        shortcut: None,
        keywords: "pin unpin tab 固定 标签页",
        action: "win.pin-current-tab",
    },
    StaticCommand {
        title: "恢复最近关闭的标签页",
        category: "标签页",
        icon: "edit-undo-symbolic",
        shortcut: Some("Ctrl+Shift+T"),
        keywords: "reopen closed tab 恢复 关闭 标签页",
        action: "win.reopen-tab",
    },
    StaticCommand {
        title: "快速切换标签页",
        category: "标签页",
        icon: "view-list-symbolic",
        shortcut: Some("Ctrl+Shift+L"),
        keywords: "switch tabs 切换 标签页",
        action: "win.switch-tabs",
    },
    StaticCommand {
        title: "保存此窗口标签页会话",
        category: "标签页",
        icon: "document-save-symbolic",
        shortcut: Some("Ctrl+Alt+S"),
        keywords: "save session tabs 保存 会话 标签页",
        action: "win.save-tabs",
    },
    StaticCommand {
        title: "恢复已保存标签页会话",
        category: "标签页",
        icon: "document-revert-symbolic",
        shortcut: Some("Ctrl+Alt+R"),
        keywords: "restore session tabs 恢复 会话 标签页",
        action: "win.restore-tabs",
    },
    StaticCommand {
        title: "新建窗口",
        category: "窗口",
        icon: "window-new-symbolic",
        shortcut: Some("Ctrl+N"),
        keywords: "new window 新建 窗口",
        action: "win.new-window",
    },
    StaticCommand {
        title: "查看文件操作记录",
        category: "记录",
        icon: "document-open-recent-symbolic",
        shortcut: None,
        keywords: "operation history journal log 操作 记录 历史",
        action: "win.operation-history",
    },
    StaticCommand {
        title: "查看复制记录",
        category: "记录",
        icon: "document-open-recent-symbolic",
        shortcut: None,
        keywords: "copy journal 复制 记录",
        action: "win.copy-journal",
    },
    StaticCommand {
        title: "查看批量操作结果",
        category: "记录",
        icon: "emblem-documents-symbolic",
        shortcut: None,
        keywords: "batch result report 批量 结果",
        action: "win.batch-copy-result",
    },
    StaticCommand {
        title: "最近打开的内容",
        category: "工具",
        icon: "document-open-recent-symbolic",
        shortcut: None,
        keywords: "recent files history 最近 打开",
        action: "win.recent-content",
    },
    StaticCommand {
        title: "打开主目录回收站",
        category: "导航",
        icon: "user-trash-symbolic",
        shortcut: None,
        keywords: "trash bin 回收站",
        action: "win.home-trash",
    },
    StaticCommand {
        title: "按通配符选择文件（*.png, *.rs）",
        category: "选区",
        icon: "edit-select-all-symbolic",
        shortcut: Some("Ctrl+M"),
        keywords: "select pattern glob wildcard 通配符 批量 选择",
        action: "win.select-by-pattern",
    },
    StaticCommand {
        title: "全选当前目录项目",
        category: "选区",
        icon: "edit-select-all-symbolic",
        shortcut: Some("Ctrl+A"),
        keywords: "select all 全选",
        action: "win.select-all",
    },
    StaticCommand {
        title: "反选当前目录项目",
        category: "选区",
        icon: "edit-select-all-symbolic",
        shortcut: Some("Ctrl+I"),
        keywords: "invert selection 反选",
        action: "win.invert-selection",
    },
    StaticCommand {
        title: "快捷键一览",
        category: "帮助",
        icon: "preferences-desktop-keyboard-shortcuts-symbolic",
        shortcut: Some("F1"),
        keywords: "shortcuts help keys 快捷键 帮助",
        action: "win.show-shortcuts",
    },
];

/// Fuzzy multi-token matcher: every whitespace-separated token must match.
/// Prefers exact prefix > contiguous substring > ordered subsequence.
pub(crate) fn score_match(query: &str, title: &str, keywords: &str) -> Option<u32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(100);
    }
    let title_lower = title.to_lowercase();
    let haystack = format!("{title_lower} {}", keywords.to_lowercase());
    let mut total = 0u32;
    for token in trimmed.split_whitespace() {
        let token = token.to_lowercase();
        let token_score = if title_lower.starts_with(&token) {
            400
        } else if title_lower.contains(&token) {
            280
        } else if haystack.contains(&token) {
            180
        } else if let Some(gap_penalty) = subsequence_penalty(&token, &title_lower) {
            120u32.saturating_sub(gap_penalty)
        } else {
            let gap_penalty = subsequence_penalty(&token, &haystack)?;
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
) -> Vec<CommandEntry> {
    let mut entries = Vec::with_capacity(STATIC_COMMANDS.len() + places.len() + 32);
    if state.borrow().in_knowledge() {
        for (doc_id, path) in knowledge.quick_open_documents().into_iter().take(64) {
            let display = jwm_file_core::display_native_name(path.as_os_str());
            let name = path
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_else(|| display.clone());
            entries.push(CommandEntry {
                title: format!("打开资料：{name}"),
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
    for cmd in STATIC_COMMANDS {
        entries.push(CommandEntry {
            title: cmd.title.to_string(),
            subtitle: None,
            category: cmd.category,
            icon: cmd.icon,
            shortcut: cmd.shortcut,
            keywords: format!("{} {}", cmd.category, cmd.keywords),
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
                title: format!("切换到标签页：{}", tab.title),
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
            title: format!("前往：{name}"),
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
            keywords: format!("goto place folder 前往 位置 {name} {display}"),
            target: CommandTarget::Navigate(path.clone()),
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
            title: format!("最近访问：{name}"),
            subtitle: Some(display.clone()),
            category: "历史",
            icon: "document-open-recent-symbolic",
            shortcut: None,
            keywords: format!("history recent back 历史 最近 访问 {name} {display}"),
            target: CommandTarget::Navigate(path),
        });
    }

    // Add quick color tag commands
    for color in crate::file_tags::TagColor::ALL {
        entries.push(CommandEntry {
            title: format!("颜色标签：标记 / 取消「{}」", color.label()),
            subtitle: Some("对当前选中项目切换颜色标签".into()),
            category: "标签",
            icon: "starred-symbolic",
            shortcut: None,
            keywords: format!(
                "tag color label 颜色 标签 {} {}",
                color.key(),
                color.label()
            ),
            target: CommandTarget::Action {
                name: "win.toggle-tag",
                parameter: Some(color.key().to_variant()),
            },
        });
    }

    // Add GTK bookmarks for instant navigation
    let bookmark_file = glib::user_config_dir().join("gtk-3.0").join("bookmarks");
    if let Ok(raw) = std::fs::read_to_string(bookmark_file) {
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (uri, custom_label) = match line.split_once(' ') {
                Some((u, l)) => (u, Some(l.trim())),
                None => (line, None),
            };
            if !uri.starts_with("file://") {
                continue;
            }
            let file = gio::File::for_uri(uri);
            let Some(path) = file.path() else {
                continue;
            };
            if places.iter().any(|(_, p)| p == &path) {
                continue;
            }
            let display = jwm_file_core::display_native_name(path.as_os_str());
            let title_name = custom_label
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .or_else(|| path.file_name().map(jwm_file_core::display_native_name))
                .unwrap_or_else(|| display.clone());
            entries.push(CommandEntry {
                title: format!("书签：{title_name}"),
                subtitle: Some(display.clone()),
                category: "书签",
                icon: "user-bookmarks-symbolic",
                shortcut: None,
                keywords: format!("bookmark goto 书签 前往 {title_name} {display}"),
                target: CommandTarget::Navigate(path),
            });
        }
    }

    // Add UI Density & Color Scheme appearance commands
    for (_, key, label) in crate::browser_chrome::UiDensity::ALL {
        entries.push(CommandEntry {
            title: format!("界面密度：{label}"),
            subtitle: Some("实时调整列表行高、网格间距与工具栏节奏".into()),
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
            title: format!("外观主题：{label}"),
            subtitle: Some("在系统自适应、浅色与深色界面之间即时切换".into()),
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

fn build_row(entry: &CommandEntry) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    hbox.set_margin_start(4);
    hbox.set_margin_end(4);

    let icon = gtk::Image::from_icon_name(entry.icon);
    icon.set_pixel_size(16);
    icon.add_css_class("dim-label");
    hbox.append(&icon);

    let texts = gtk::Box::new(gtk::Orientation::Vertical, 1);
    texts.set_hexpand(true);
    let title = gtk::Label::new(Some(&entry.title));
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    texts.append(&title);
    if let Some(sub) = &entry.subtitle {
        let subtitle = gtk::Label::new(Some(sub));
        subtitle.add_css_class("dim-label");
        subtitle.set_xalign(0.0);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        texts.append(&subtitle);
    }
    hbox.append(&texts);

    let category = gtk::Label::new(Some(entry.category));
    category.add_css_class("jwm-palette-badge");
    category.add_css_class(category_css_class(entry.category));
    category.set_valign(gtk::Align::Center);
    hbox.append(&category);

    if let Some(shortcut) = entry.shortcut {
        let keycap = gtk::Label::new(Some(shortcut));
        keycap.add_css_class("jwm-keycap");
        keycap.set_valign(gtk::Align::Center);
        hbox.append(&keycap);
    }

    row.set_child(Some(&hbox));
    row
}

fn show(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    places: &Rc<Vec<(&'static str, PathBuf)>>,
    knowledge: &Rc<crate::knowledge_ui::View>,
    navigate: &Rc<dyn Fn(PathBuf)>,
) -> gtk::Window {
    let dialog = gtk::Window::builder()
        .title(TITLE)
        .transient_for(parent)
        .modal(false)
        .destroy_with_parent(true)
        .default_width(580)
        .default_height(440)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.add_css_class("jwm-command-palette");
    dialog.set_widget_name("jwm-files-command-palette");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.set_margin_start(14);
    root.set_margin_end(14);
    root.set_margin_top(12);
    root.set_margin_bottom(12);

    let placeholder = if state.borrow().in_knowledge() {
        "搜索知识库资料、命令或操作…（Ctrl+K / Ctrl+P）"
    } else {
        "输入命令、操作、标签页或位置名称…（支持中英文模糊搜索）"
    };
    let search = gtk::SearchEntry::builder()
        .placeholder_text(placeholder)
        .hexpand(true)
        .build();
    search.set_widget_name("jwm-files-palette-search");
    search.add_css_class("jwm-palette-search");
    root.append(&search);

    let count_label = gtk::Label::new(None);
    count_label.add_css_class("dim-label");
    count_label.set_xalign(0.0);
    count_label.set_margin_start(4);
    root.append(&count_label);

    let list = gtk::ListBox::new();
    list.set_widget_name("jwm-files-palette-list");
    list.add_css_class("jwm-palette-list");
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(true);

    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list)
        .build();
    root.append(&scroll);

    let footer = gtk::Label::new(Some("↑/↓ 选择 · Enter 执行 · Esc 关闭"));
    footer.add_css_class("dim-label");
    footer.set_xalign(0.0);
    footer.set_margin_start(4);
    root.append(&footer);

    dialog.set_child(Some(&root));

    let catalog = Rc::new(build_catalog(state, places, knowledge));
    let filtered: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));

    let execute = Rc::new({
        let (parent, dialog, catalog, filtered, navigate) = (
            parent.downgrade(),
            dialog.downgrade(),
            catalog.clone(),
            filtered.clone(),
            navigate.clone(),
        );
        move |row_index: i32| {
            let Some(&catalog_index) = filtered.borrow().get(row_index as usize) else {
                return;
            };
            let target = catalog[catalog_index].target.clone();
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            match target {
                CommandTarget::Action { name, parameter } => {
                    if let Some(parent) = parent.upgrade() {
                        let _ = WidgetExt::activate_action(&parent, name, parameter.as_ref());
                    }
                }
                CommandTarget::Navigate(path) => {
                    navigate(path);
                }
            }
        }
    });

    let refresh = Rc::new({
        let (list, count_label, catalog, filtered) = (
            list.clone(),
            count_label.clone(),
            catalog.clone(),
            filtered.clone(),
        );
        move |query: &str| {
            let mut scored: Vec<(u32, usize)> = catalog
                .iter()
                .enumerate()
                .filter_map(|(idx, entry)| {
                    score_match(query, &entry.title, &entry.keywords).map(|score| (score, idx))
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            let indices: Vec<usize> = scored.into_iter().map(|(_, idx)| idx).collect();
            for &idx in &indices {
                list.append(&build_row(&catalog[idx]));
            }
            if indices.is_empty() {
                count_label.set_text("没有匹配的命令或位置");
            } else {
                count_label.set_text(&format!("匹配 {} 项", indices.len()));
                if let Some(first) = list.row_at_index(0) {
                    list.select_row(Some(&first));
                }
            }
            filtered.replace(indices);
        }
    });

    refresh("");

    search.connect_changed({
        let refresh = refresh.clone();
        move |entry| {
            refresh(entry.text().as_str());
        }
    });

    list.connect_row_activated({
        let execute = execute.clone();
        move |_, row| {
            execute(row.index());
        }
    });

    // Navigate results without moving keyboard focus away from the search entry.
    let adjustment = scroll.vadjustment();
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let (dialog, list, execute) = (dialog.downgrade(), list.clone(), execute.clone());
        let reveal_list = list.clone();
        let select_and_reveal = move |row: &gtk::ListBoxRow| {
            reveal_list.select_row(Some(row));
            if let Some(bounds) = row.compute_bounds(&reveal_list) {
                let top = f64::from(bounds.y());
                adjustment.clamp_page(top, top + f64::from(bounds.height()));
            }
        };
        move |_, key, _, _| match key {
            gdk::Key::Escape => {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
                glib::Propagation::Stop
            }
            gdk::Key::Down => {
                let current = list.selected_row().map_or(-1, |r| r.index());
                if let Some(next) = list.row_at_index(current + 1) {
                    select_and_reveal(&next);
                }
                glib::Propagation::Stop
            }
            gdk::Key::Up => {
                let current = list.selected_row().map_or(0, |r| r.index());
                if current > 0
                    && let Some(prev) = list.row_at_index(current - 1)
                {
                    select_and_reveal(&prev);
                }
                glib::Propagation::Stop
            }
            gdk::Key::Return | gdk::Key::KP_Enter => {
                if let Some(selected) = list.selected_row() {
                    execute(selected.index());
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            }
            _ => glib::Propagation::Proceed,
        }
    });
    dialog.add_controller(keys);

    // Keep typing routed to the search entry even after Up/Down focus movement.
    let list_keys = gtk::EventControllerKey::new();
    list_keys.connect_key_pressed({
        let search = search.downgrade();
        move |_, key, _, modifiers| {
            if modifiers.is_empty()
                && key.to_unicode().is_some_and(|ch| !ch.is_control())
                && let Some(search) = search.upgrade()
            {
                search.grab_focus();
                search.set_position(-1);
            }
            glib::Propagation::Proceed
        }
    });
    list.add_controller(list_keys);

    dialog.present();
    search.grab_focus();
    dialog
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    places: Rc<Vec<(&'static str, PathBuf)>>,
    knowledge: Rc<crate::knowledge_ui::View>,
    navigate: impl Fn(PathBuf) + 'static,
) {
    let action = gio::SimpleAction::new("command-palette", None);
    let weak_window = window.downgrade();
    let state = state.clone();
    let navigate: Rc<dyn Fn(PathBuf)> = Rc::new(navigate);
    let active = glib::WeakRef::<gtk::Window>::new();
    action.connect_activate(move |_, _| {
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        if let Some(window) = weak_window.upgrade() {
            let panel = show(&window, &state, &places, &knowledge, &navigate);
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
    fn multi_token_query_requires_all_terms() {
        assert!(score_match("batch regex", "批量重命名", "batch rename regex").is_some());
        assert!(score_match("batch missing", "批量重命名", "batch rename regex").is_none());
        assert_eq!(score_match("   ", "任何标题", ""), Some(100));
    }
}
