//! Visible labels remain separate from searchable aliases and CSS identifiers.
use super::Language;
use jwm_content_ui::Labels;

pub(super) fn labels(lang: Language, knowledge: bool) -> Labels {
    let placeholder = if knowledge {
        lang.text(
            "搜索知识库资料、命令或操作…（Ctrl+K / Ctrl+P）",
            "Find documents or commands… (Ctrl+K / Ctrl+P)",
        )
    } else {
        lang.text(
            "搜索命令、快捷键、标签页或位置…",
            "Find commands, shortcuts, tabs or places…",
        )
    };
    Labels {
        search: lang.text("搜索命令与位置", "Search commands and places"),
        placeholder,
        empty: lang.text("没有匹配的命令或位置", "No matching commands or places"),
        clear: lang.text("清空搜索", "Clear search"),
        close: lang.text("关闭", "Close"),
        count: match lang {
            Language::Chinese => |position, total| match total {
                0 => "匹配 0 项".into(),
                1 => "匹配 1 项".into(),
                _ => format!("第 {position} 项，共 {total} 项"),
            },
            Language::English => |position, total| match total {
                0 => "No matches".into(),
                1 => "1 match".into(),
                _ => format!("{position} of {total}"),
            },
        },
        hints: match lang {
            Language::Chinese => &[("↑ ↓", "选择"), ("Enter", "执行")],
            Language::English => &[("↑ ↓", "Select"), ("Enter", "Run")],
        },
    }
}

pub(super) fn category(zh: &'static str, language: Language) -> &'static str {
    if language == Language::Chinese {
        return zh;
    }
    match zh {
        "书签" => "Bookmark",
        "位置" => "Place",
        "历史" => "History",
        "外观" => "Appearance",
        "导航" => "Navigation",
        "工具" => "Tool",
        "帮助" => "Help",
        "操作" => "Action",
        "文件" => "File",
        "查找" => "Search",
        "标签" => "Tag",
        "标签页" => "Tab",
        "知识库" => "Knowledge",
        "窗口" => "Window",
        "视图" => "View",
        "记录" => "History",
        "选区" => "Selection",
        _ => zh,
    }
}

pub(super) fn place(zh: &'static str, language: Language) -> &'static str {
    if language == Language::Chinese {
        return zh;
    }
    match zh {
        "主目录" => "Home",
        "桌面" => "Desktop",
        "文档" => "Documents",
        "下载" => "Downloads",
        "图片" => "Pictures",
        "音乐" => "Music",
        "视频" => "Videos",
        "公共" => "Public",
        "模板" => "Templates",
        _ => zh,
    }
}
