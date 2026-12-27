//! Categorized keyboard shortcuts reference for JWM Files.
use crate::browser_chrome;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};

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
            ("Ctrl+= / - / 0", "放大 / 缩小 / 重置图标大小"),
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
            ("Delete", "移到回收站"),
        ],
    ),
    (
        "标签页与窗口",
        &[
            ("Ctrl+T", "新建标签页"),
            ("Ctrl+W", "关闭当前标签页"),
            ("Ctrl+Shift+T", "恢复最近关闭的标签页"),
            ("Ctrl+PageUp / PageDown", "切换到上一 / 下一标签页"),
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
            ("Ctrl+Alt+S / R", "保存 / 恢复窗口标签页"),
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
            ("直接键入字符", "按前缀快速定位文件（连按同字母循环跳转）"),
            (
                "拖拽到文件夹 / 标签页 / 路径 / 侧栏 / 书签 / 目录树",
                "复制单个或多个所选项目到目标目录",
            ),
            ("Ctrl+M", "按通配符批量选择（支持 *.png, *.rs 等多模式）"),
            ("Ctrl+Shift+M", "选择与当前项同扩展名 / 同类型的全部项目"),
            (
                "对照栏 Ctrl+F / 框选 / 拖拽 / 右键",
                "实时筛选对照目录、框选多文件、双向拖放/一键批量复制与右键菜单",
            ),
            (
                "对照栏快捷键",
                "Ctrl+A 全选、Ctrl+Shift+A 清选、Ctrl+Shift+M 选同类型、Ctrl+Shift+C 复制路径、Alt+←/→/↑ 导航、F5 刷新",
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

fn build_card(title: &str, items: &[(&str, &str)]) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("jwm-shortcuts-card");
    let heading = gtk::Label::new(Some(title));
    heading.add_css_class("heading");
    heading.set_xalign(0.0);
    heading.set_margin_bottom(2);
    card.append(&heading);

    for &(keys, description) in items {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("jwm-shortcut-row");
        let desc = gtk::Label::new(Some(description));
        desc.set_xalign(0.0);
        desc.set_hexpand(true);
        desc.set_wrap(true);
        let badge = gtk::Label::new(Some(keys));
        badge.add_css_class("jwm-keycap");
        badge.set_halign(gtk::Align::End);
        badge.set_valign(gtk::Align::Center);
        row.append(&desc);
        row.append(&badge);
        card.append(&row);
    }
    card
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

    let grid = gtk::Grid::builder()
        .column_spacing(14)
        .row_spacing(14)
        .column_homogeneous(true)
        .build();
    for (index, &(title, items)) in SECTIONS.iter().enumerate() {
        let card = build_card(title, items);
        let col = (index % 2) as i32;
        let row = (index / 2) as i32;
        grid.attach(&card, col, row, 1, 1);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&grid)
        .build();
    root.append(&scroll);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let tip = gtk::Label::new(Some("按 Esc 关闭此窗口"));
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
    footer.append(&tip);
    footer.append(&close);
    root.append(&footer);
    panel.set_child(Some(&root));

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let panel = panel.downgrade();
        move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(panel) = panel.upgrade()
            {
                panel.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    panel.add_controller(keys);
    panel.present();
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
