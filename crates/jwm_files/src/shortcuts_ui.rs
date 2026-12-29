//! Categorized keyboard shortcuts reference for JWM Files.
use crate::browser_chrome;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{cell::Cell, rc::Rc};

const TITLE: &str = "JWM Files · 快捷键一览";

const SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "导航与视图",
        &[
            (
                "Ctrl+L",
                "编辑本地路径或 SSH、Docker 地址（本地路径支持 Tab 补全）",
            ),
            ("Alt+← / Alt+→ / 鼠标侧键", "后退 / 前进"),
            ("Alt+↑ / Backspace", "返回上一级目录"),
            ("Alt+↓", "打开目录历史菜单"),
            ("F5", "刷新当前目录"),
            ("Ctrl+1 / Ctrl+2", "切换列表 / 图标视图"),
            ("Ctrl+= / Ctrl+- / Ctrl+0", "放大 / 缩小 / 重置图标大小"),
            ("Ctrl+H", "切换显示隐藏文件"),
            ("F9", "显示或隐藏侧栏"),
            ("Alt+P", "显示或隐藏预览与详情侧栏（含颜色标签）"),
            ("Alt+U", "打开当前目录空间分析（按大小与类型统计）"),
            ("Alt+D", "查找重复文件（只读 SHA-256 校验）"),
            ("F3 / F6", "开关目录对照双栏 / 在主栏与对照栏间切换焦点"),
            ("Ctrl+K", "打开命令面板（模糊搜索操作、位置与标签页）"),
        ],
    ),
    (
        "文件操作",
        &[
            ("Ctrl+Shift+N", "新建文件夹"),
            ("Ctrl+Alt+N", "新建空文件"),
            ("F2", "重命名（多选时批量重命名）"),
            ("Ctrl+Z / Ctrl+Shift+Z", "撤销 / 重做文件操作"),
            ("Ctrl+C / Ctrl+X", "复制 / 剪切选中项目"),
            ("Ctrl+V", "粘贴到当前目录"),
            ("Ctrl+Shift+V", "粘贴为不覆盖副本"),
            ("Ctrl+Shift+D", "在当前目录创建副本"),
            ("Ctrl+Shift+C", "复制完整路径（多选时逐行复制全部路径）"),
            ("Ctrl+Alt+C", "复制名称（多选时逐行复制全部文件名）"),
            (
                "Ctrl+Alt+Shift+C",
                "复制为 Bash/Zsh 终端参数（保留原始文件名字节）",
            ),
            ("Delete", "移到回收站"),
        ],
    ),
    (
        "标签页与窗口",
        &[
            ("Ctrl+T", "新建标签页"),
            ("Ctrl+W", "关闭当前标签页"),
            ("Ctrl+Shift+T", "恢复最近关闭的标签页"),
            ("Ctrl+PageUp / Ctrl+PageDown", "切换到上一 / 下一标签页"),
            (
                "Alt+1 ~ Alt+9",
                "快速跳转到第 1~9 个标签页（Alt+9 跳至末页）",
            ),
            ("Ctrl+Shift+L", "快速搜索并切换标签页"),
            ("Ctrl+Enter", "在新标签页打开选中文件夹"),
            (
                "中键点击文件夹 / 路径 / 侧栏 / 书签 / 目录树",
                "在新标签页打开对应目录",
            ),
            ("双击标签栏空白处", "新建标签页"),
            ("Ctrl+N", "打开新窗口"),
            ("Ctrl+Alt+S / Ctrl+Alt+R", "保存 / 恢复窗口标签页"),
        ],
    ),
    (
        "查找、预览与工具",
        &[
            ("Ctrl+F", "当前目录查找与筛选（类型、大小、修改时间、标签）"),
            ("Ctrl+Shift+F", "在子目录中按文件名和筛选条件查找"),
            (
                "Space",
                "快速预览（文本查找/复制、图片旋转、归档筛选与解压）",
            ),
            (
                "Alt+Enter",
                "查看属性（支持文件夹大小、权限编辑与 SHA-256）",
            ),
            ("Ctrl+Alt+O", "选择打开方式"),
            ("Ctrl+D", "将当前目录加入 GTK 书签"),
            ("Ctrl+Shift+Enter", "在当前目录打开终端"),
            ("Alt+K", "切换知识库模式 / 文件浏览模式"),
            ("Ctrl+A / Ctrl+I / Ctrl+Shift+A", "全选 / 反选 / 清除选区"),
            (
                "拖拽空白区域 / Ctrl+拖拽",
                "鼠标框选多个文件（点击空白处清除选区）",
            ),
            (
                "两个窗格直接键入字符",
                "按前缀快速定位\n无前缀匹配时查找名称子串",
            ),
            (
                "连按同字母 / ↑ / ↓",
                "在快速定位结果中循环跳转\n↑ 上一项，↓ 下一项",
            ),
            (
                "定位时 Backspace / Esc",
                "Backspace 删除末尾字符\nEsc 清除快速定位",
            ),
            (
                "拖拽到文件夹 / 标签页 / 路径 / 侧栏 / 书签 / 目录树",
                "复制单个或多个所选项目到目标目录",
            ),
            ("Ctrl+M", "按通配符批量选择（支持 *.png, *.rs 等多模式）"),
            ("Ctrl+Shift+M", "选择与当前项同扩展名 / 同类型的全部项目"),
            (
                "Ctrl+Alt+Z",
                "恢复 / 切换上次批量选区（全选、反选、清除、同类型）",
            ),
            (
                "对照栏 Ctrl+F / 框选 / 拖拽 / 右键",
                "实时筛选、框选、双向复制\n右键打开所选项目菜单",
            ),
            (
                "对照栏 Enter / Esc",
                "筛选后 Enter 返回文件列表\nEsc 退出筛选并清空条件",
            ),
            (
                "对照栏 Ctrl+A / Ctrl+I / Ctrl+Shift+A",
                "全选 / 反选 / 清除选区",
            ),
            ("对照栏 Ctrl+Alt+Z", "恢复 / 切换上次批量选区（独立于主栏）"),
            (
                "对照栏 Ctrl+Shift+M / Ctrl+Shift+C",
                "选择同类型 / 复制完整路径",
            ),
            ("对照栏 Ctrl+Alt+Shift+C", "复制为 Bash/Zsh 终端参数"),
            (
                "对照栏 Alt+← / Alt+→ / Alt+↑ / F5",
                "后退 / 前进 / 上一级 / 刷新",
            ),
            ("Shift+F10 / Menu", "打开上下文菜单"),
            ("F1", "打开快捷键一览"),
        ],
    ),
    (
        "知识库工作区",
        &[
            ("Alt+K", "切换知识库模式 / 返回文件浏览"),
            (
                "Ctrl+P / Ctrl+K",
                "打开命令面板并快速跳转当前空间已收藏资料",
            ),
            ("Ctrl+F", "聚焦知识库全文检索与分面筛选"),
            ("Alt+Z", "切换专注阅读模式（隐藏侧栏与资料列表）"),
            ("F9", "显示或隐藏知识库左侧导航栏"),
            ("Alt+M", "切换「已收藏」与「来源文件」视图"),
            ("Alt+[ / Alt+]", "切换到上一份 / 下一份资料"),
            ("Alt+A", "打开或收起右侧 AI 研究工作台（多轮会话与引用）"),
            ("Alt+D", "创建或打开今日笔记（YYYY-MM-DD.md）"),
            ("Alt+T", "打开当前空间标签浏览器"),
            (
                "Alt+G",
                "打开空间知识图谱（显式引用、[[标题双链]]与标签关系）",
            ),
            ("Ctrl+Shift+E", "保存当前阅读器选区为可核对摘录"),
            ("Ctrl+S", "内联编辑 Markdown 时执行版本核对原子保存"),
            ("F5", "刷新知识库空间与目录"),
            ("Escape", "退出专注阅读模式或清空搜索框"),
        ],
    ),
];

struct Shortcut {
    keys: &'static str,
    description: &'static str,
    keywords: String,
}

struct Alternative {
    row: usize,
    description: &'static str,
    keywords: String,
    chord: Option<String>,
}

struct Catalog {
    rows: Vec<Shortcut>,
    alternatives: Vec<Alternative>,
}

fn keyboard_chord(label: &str) -> Option<String> {
    let label = label.split_whitespace().last()?;
    // Exclude the pointer and drag gestures printed alongside chords.
    // The shared command matcher owns modifier parsing and canonicalization.
    let key = label.rsplit('+').next()?;
    let character = key.len() == 1 && key.as_bytes()[0].is_ascii_graphic();
    let function_key = key
        .strip_prefix('F')
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=24).contains(&number));
    let named = matches!(
        key,
        "←" | "→"
            | "↑"
            | "↓"
            | "Enter"
            | "Return"
            | "Backspace"
            | "Space"
            | "Delete"
            | "Escape"
            | "Esc"
            | "Menu"
            | "PageUp"
            | "PageDown"
            | "Home"
            | "End"
            | "Tab"
    );
    (character || function_key || named).then(|| jwm_content_core::commands::shortcut_label(label))
}

fn catalog() -> Catalog {
    let rows: Vec<_> = SECTIONS
        .iter()
        .flat_map(|&(section, items)| {
            items.iter().map(move |&(keys, description)| Shortcut {
                keys,
                description,
                keywords: format!("{section} {keys}"),
            })
        })
        .collect();
    // Build the alternatives once. Mouse gestures stay searchable as text,
    // and key:none can distinguish rows without a keyboard shortcut.
    let mut alternatives = Vec::new();
    for (row, item) in rows.iter().enumerate() {
        let chords: Vec<_> = if item.keys == "Alt+1 ~ Alt+9" {
            (1..=9).map(|number| format!("Alt+{number}")).collect()
        } else {
            item.keys.split(" / ").filter_map(keyboard_chord).collect()
        };
        if chords.is_empty() {
            alternatives.push(Alternative {
                row,
                description: item.description,
                keywords: item.keywords.clone(),
                chord: None,
            });
        } else {
            for chord in chords {
                alternatives.push(Alternative {
                    row,
                    description: item.description,
                    keywords: item.keywords.clone(),
                    chord: Some(chord),
                });
            }
        }
    }
    Catalog { rows, alternatives }
}

fn matching(catalog: &Catalog, query: &str) -> Vec<usize> {
    let hits = jwm_content_core::commands::matching_fuzzy(&catalog.alternatives, query, |item| {
        (
            item.description,
            item.keywords.as_str(),
            item.chord.as_deref(),
        )
    });
    let mut seen = vec![false; catalog.rows.len()];
    hits.into_iter()
        .filter_map(|index| {
            let row = catalog.alternatives[index].row;
            if std::mem::replace(&mut seen[row], true) {
                None
            } else {
                Some(row)
            }
        })
        .collect()
}

fn build_card(title: &str, items: &[(&str, &str)]) -> (gtk::Box, Vec<gtk::Box>) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("jwm-shortcuts-card");
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    heading.set_margin_bottom(2);
    card.append(&heading);

    let mut rows = Vec::with_capacity(items.len());
    for &(keys, description) in items {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("jwm-shortcut-row");
        let desc = gtk::Label::new(Some(description));
        desc.set_xalign(0.0);
        desc.set_hexpand(true);
        desc.set_wrap(true);
        desc.set_max_width_chars(22);
        let badge = jwm_content_ui::keycap(keys);
        badge.set_halign(gtk::Align::End);
        badge.set_wrap(true);
        badge.set_max_width_chars(16);
        badge.set_width_chars(10);
        badge.set_selectable(true);
        jwm_content_ui::accessibility::set_text(&badge, keys, Some(description));
        row.append(&desc);
        row.append(&badge);
        card.append(&row);
        rows.push(row);
    }
    (card, rows)
}

fn show(parent: &gtk::ApplicationWindow) -> gtk::Window {
    let panel = gtk::Window::builder()
        .title(TITLE)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(780)
        .default_height(520)
        .build();
    panel.set_application(parent.application().as_ref());
    browser_chrome::style(&panel);
    panel.add_css_class("jwm-shortcuts-window");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(14);

    let search = gtk::SearchEntry::builder()
        .placeholder_text("搜索操作、分区或快捷键，例如 重命名、知识库、Ctrl+Shift+C")
        .hexpand(true)
        .build();
    search.set_widget_name("jwm-files-shortcuts-search");
    jwm_content_ui::accessibility::set_text(
        &search,
        "搜索快捷键",
        Some("按操作、分区或组合键筛选。Esc 清空搜索，再按一次关闭。Ctrl+F 聚焦搜索。"),
    );
    root.append(&search);

    let flow = gtk::FlowBox::builder()
        .column_spacing(14)
        .row_spacing(14)
        .min_children_per_line(1)
        .max_children_per_line(2)
        .homogeneous(true)
        .selection_mode(gtk::SelectionMode::None)
        .valign(gtk::Align::Start)
        .build();
    flow.set_widget_name("jwm-files-shortcuts-cards");
    let mut cards = Vec::new();
    for &(title, items) in SECTIONS {
        let (card, rows) = build_card(title, items);
        let child = gtk::FlowBoxChild::new();
        child.set_child(Some(&card));
        flow.insert(&child, -1);
        cards.push((child, rows));
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&flow)
        .build();
    scroll.set_widget_name("jwm-files-shortcuts-results");
    root.append(&scroll);

    let empty = gtk::Box::new(gtk::Orientation::Vertical, 12);
    empty.set_widget_name("jwm-files-shortcuts-empty");
    empty.set_valign(gtk::Align::Center);
    empty.set_vexpand(true);
    empty.set_visible(false);
    let message = gtk::Label::new(Some("没有匹配的快捷键，请缩短搜索或清空后查看全部操作。"));
    message.set_wrap(true);
    message.set_justify(gtk::Justification::Center);
    empty.append(&message);
    let clear = gtk::Button::with_label("清空搜索");
    clear.set_widget_name("jwm-files-shortcuts-clear");
    clear.set_halign(gtk::Align::Center);
    clear.connect_clicked({
        let search = search.downgrade();
        move |_| {
            if let Some(search) = search.upgrade() {
                search.set_text("");
                search.grab_focus();
            }
        }
    });
    empty.append(&clear);
    root.append(&empty);

    let count = gtk::Label::new(None);
    count.set_widget_name("jwm-files-shortcuts-count");
    count.add_css_class("dim-label");
    count.set_xalign(0.0);
    let catalog = catalog();
    count.set_text(&format!("共 {} 项快捷键", catalog.rows.len()));
    search.connect_changed({
        let (scroll, empty, count) = (scroll.downgrade(), empty.downgrade(), count.downgrade());
        move |search| {
            let hits = matching(&catalog, search.text().as_str());
            let mut visible = vec![false; catalog.rows.len()];
            for &index in &hits {
                visible[index] = true;
            }
            let mut index = 0;
            for (card, rows) in &cards {
                let mut any = false;
                for row in rows {
                    row.set_visible(visible[index]);
                    any |= visible[index];
                    index += 1;
                }
                card.set_visible(any);
            }
            if let Some(scroll) = scroll.upgrade() {
                scroll.set_visible(!hits.is_empty());
                scroll.vadjustment().set_value(0.0);
            }
            if let Some(empty) = empty.upgrade() {
                empty.set_visible(hits.is_empty());
            }
            if let Some(count) = count.upgrade() {
                count.set_text(&format!("{} / {} 项快捷键", hits.len(), catalog.rows.len()));
            }
        }
    });

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let tip = gtk::Label::new(Some("Esc 清空搜索 / 关闭 · Ctrl+F 搜索"));
    tip.add_css_class("dim-label");
    tip.set_xalign(0.0);
    tip.set_hexpand(true);
    let close = gtk::Button::with_label("关闭");
    close.connect_clicked({
        let panel = panel.downgrade();
        move |_| {
            if let Some(panel) = panel.upgrade() {
                panel.close();
            }
        }
    });
    footer.append(&count);
    footer.append(&tip);
    footer.append(&close);
    root.append(&footer);
    panel.set_child(Some(&root));

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let composing = Rc::new(Cell::new(false));
    if let Some(text) = search.delegate().and_downcast::<gtk::Text>() {
        text.set_max_length(256);
        text.connect_preedit_changed({
            let composing = composing.clone();
            move |_, value| composing.set(!value.is_empty())
        });
    }
    keys.connect_key_pressed({
        let panel = panel.downgrade();
        let search = search.downgrade();
        move |_, key, _, modifiers| {
            if composing.get() {
                return glib::Propagation::Proceed;
            }
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let Some(search) = search.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if matches!(key, gdk::Key::f | gdk::Key::F) && mods == gdk::ModifierType::CONTROL_MASK {
                search.grab_focus();
                search.select_region(0, -1);
                return glib::Propagation::Stop;
            }
            if matches!(key, gdk::Key::u | gdk::Key::U) && mods == gdk::ModifierType::CONTROL_MASK {
                search.set_text("");
                search.grab_focus();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape && mods.is_empty() {
                if search.text().is_empty() {
                    if let Some(panel) = panel.upgrade() {
                        panel.close();
                    }
                } else {
                    search.set_text("");
                    search.grab_focus();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    panel.add_controller(keys);
    panel.present();
    search.grab_focus();
    panel
}

pub(super) fn install(app: &gtk::Application, window: &gtk::ApplicationWindow) {
    let action = gio::SimpleAction::new("show-shortcuts", None);
    let weak_window = window.downgrade();
    let active = glib::WeakRef::<gtk::Window>::new();
    action.connect_activate(move |_, _| {
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        if let Some(window) = weak_window.upgrade() {
            let panel = show(&window);
            active.set(Some(&panel));
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.show-shortcuts", &["F1"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_search_matches_operations_sections_and_chords() {
        let catalog = catalog();
        let rename = matching(&catalog, "重命名");
        assert!(rename.iter().any(|&index| catalog.rows[index].keys == "F2"));
        let knowledge = matching(&catalog, "知识库工作区");
        assert!(!knowledge.is_empty());
        assert!(
            knowledge
                .iter()
                .all(|&index| catalog.rows[index].keywords.starts_with("知识库工作区 "))
        );
        let chords = matching(&catalog, "key:Ctrl+Shift+C");
        assert!(
            chords
                .iter()
                .any(|&index| catalog.rows[index].keys == "Ctrl+Shift+C")
        );
        let alternatives = matching(&catalog, "key:Ctrl+I");
        assert!(
            alternatives
                .iter()
                .any(|&index| catalog.rows[index].keys.contains("Ctrl+I"))
        );
        let page_down = matching(&catalog, "key:Ctrl+PageDown");
        assert!(
            page_down
                .iter()
                .any(|&index| catalog.rows[index].keys == "Ctrl+PageUp / Ctrl+PageDown")
        );
        assert!(matching(&catalog, "key:Alt+Backspace").is_empty());
        assert!(matching(&catalog, "key:Shift+Menu").is_empty());
        assert!(matching(&catalog, "key:Ctrl+框选").is_empty());
        assert!(!matching(&catalog, "key:Backspace").is_empty());
        assert!(!matching(&catalog, "key:Menu").is_empty());
        assert!(!matching(&catalog, "key:Alt+5").is_empty());
        assert!(
            matching(&catalog, "key:none")
                .iter()
                .any(|&index| { catalog.rows[index].keys == "双击标签栏空白处" })
        );
        assert!(
            matching(&catalog, "key:any")
                .iter()
                .all(|&index| { catalog.rows[index].keys != "双击标签栏空白处" })
        );
        assert!(matching(&catalog, "definitely-unmatched-shortcut-xyz").is_empty());
        assert_eq!(matching(&catalog, "").len(), catalog.rows.len());
    }

    fn named(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if root.widget_name() == name {
            return Some(root.clone());
        }
        let mut next = root.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            if let Some(found) = named(&child, name) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    #[ignore = "requires a private native X11 or Wayland display; run in its own process"]
    fn native_shortcut_help_filters_recovers_and_clears_before_closing() {
        use glib::translate::IntoGlib;
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ShortcutHelpAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::builder().application(&app).build();
        let panel = show(&parent);
        let root = panel.upcast_ref::<gtk::Widget>();
        let search = named(root, "jwm-files-shortcuts-search")
            .unwrap()
            .downcast::<gtk::SearchEntry>()
            .unwrap();
        let results = named(root, "jwm-files-shortcuts-results").unwrap();
        let empty = named(root, "jwm-files-shortcuts-empty").unwrap();
        let clear = named(root, "jwm-files-shortcuts-clear")
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        let count = named(root, "jwm-files-shortcuts-count")
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        search.set_text("重命名");
        assert!(results.is_visible());
        assert!(!empty.is_visible());
        assert!(count.text().starts_with("1 /"));
        search.set_text("definitely-unmatched-shortcut-xyz");
        assert!(!results.is_visible());
        assert!(empty.is_visible());
        clear.emit_clicked();
        assert!(search.text().is_empty());
        assert!(results.is_visible());
        assert!(!empty.is_visible());
        let controllers = panel.observe_controllers();
        let keys = (0..controllers.n_items())
            .find_map(|index| {
                controllers
                    .item(index)
                    .and_downcast::<gtk::EventControllerKey>()
            })
            .unwrap();
        search.set_text("知识库");
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[
                &gdk::Key::Escape.into_glib(),
                &0u32,
                &gdk::ModifierType::empty(),
            ]
        ));
        assert!(search.text().is_empty());
        assert!(panel.is_visible());
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[
                &gdk::Key::Escape.into_glib(),
                &0u32,
                &gdk::ModifierType::empty(),
            ]
        ));
        assert!(!panel.is_visible());
        parent.destroy();
    }
}
