//! Primary navigation and presentation controls for the browser window.
use crate::{navigation::Navigation, navigation_history, primary_list};
use gtk4::{self as gtk, gio, prelude::*};

pub(super) struct Toolbar {
    pub(super) container: gtk::Box,
    pub(super) location_bar: gtk::Stack,
    pub(super) address: gtk::Entry,
    pub(super) history: gtk::MenuButton,
    pub(super) task_center: gtk::MenuButton,
    pub(super) file_actions: gtk::MenuButton,
    pub(super) hidden: gtk::ToggleButton,
    pub(super) view_toggle: gtk::ToggleButton,
    pub(super) zoom_reset: gtk::Button,
}

fn command(icon: &str, action: &str, label: &str, shortcut: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_action_name(Some(action));
    button.set_tooltip_text(Some(&format!("{label}（{shortcut}）")));
    crate::browser_chrome::accessible_text(&button, label, Some(shortcut));
    button
}

fn view_menu(
    hidden: &gtk::ToggleButton,
    icons: &gtk::ToggleButton,
) -> (gtk::MenuButton, gtk::Button) {
    let container = gtk::Box::new(gtk::Orientation::Vertical, 8);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(6);
    container.set_margin_end(6);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    controls.set_widget_name("jwm-files-view-controls");
    let modes = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    modes.add_css_class("jwm-segmented-control");
    let list = gtk::ToggleButton::with_label("列表");
    list.set_tooltip_text(Some("列表视图（Ctrl+1）"));
    list.set_group(Some(icons));
    list.set_action_name(Some("win.show-list"));
    // Revealing files and enabling details can also switch the view directly.
    icons
        .bind_property("active", &list, "active")
        .invert_boolean()
        .sync_create()
        .build();
    modes.append(&list);
    modes.append(icons);
    controls.append(&modes);
    controls.append(hidden);
    container.append(&controls);

    let zoom_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    zoom_row.add_css_class("jwm-zoom-bar");
    let zoom_label = gtk::Label::new(Some("图标大小"));
    zoom_label.add_css_class("dim-label");
    zoom_label.set_xalign(0.0);
    zoom_label.set_hexpand(true);
    let zoom_controls = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    zoom_controls.set_widget_name("jwm-files-zoom-controls");
    zoom_controls.add_css_class("jwm-segmented-control");
    let zoom_out = command("zoom-out-symbolic", "win.zoom-out", "缩小图标", "Ctrl+-");
    let zoom_reset = gtk::Button::with_label("100%");
    zoom_reset.set_widget_name("jwm-files-zoom-reset");
    zoom_reset.add_css_class("jwm-numeric");
    zoom_reset.set_action_name(Some("win.zoom-reset"));
    zoom_reset.set_tooltip_text(Some("重置图标大小（Ctrl+0）；图标视图可用 Ctrl+滚轮缩放"));
    let zoom_in = command("zoom-in-symbolic", "win.zoom-in", "放大图标", "Ctrl+=");
    zoom_controls.append(&zoom_out);
    zoom_controls.append(&zoom_reset);
    zoom_controls.append(&zoom_in);
    zoom_row.append(&zoom_label);
    zoom_row.append(&zoom_controls);
    container.append(&zoom_row);

    // Interface Density segmented control
    let density_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    density_row.add_css_class("jwm-view-popover-section");
    let density_label = gtk::Label::new(Some("界面密度"));
    density_label.add_css_class("dim-label");
    density_label.set_xalign(0.0);
    density_label.set_hexpand(true);
    let density_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    density_group.set_widget_name("jwm-files-density-controls");
    density_group.add_css_class("jwm-segmented-control");
    let mut density_leader: Option<gtk::ToggleButton> = None;
    let active_density = crate::browser_chrome::current_density();
    for (variant, key, title) in crate::browser_chrome::UiDensity::ALL {
        let btn = gtk::ToggleButton::with_label(title);
        btn.set_widget_name(&format!("jwm-files-density-{key}"));
        btn.set_action_name(Some("win.ui-density"));
        btn.set_action_target_value(Some(&key.to_variant()));
        if let Some(leader) = &density_leader {
            btn.set_group(Some(leader));
        } else {
            density_leader = Some(btn.clone());
        }
        if variant == active_density {
            btn.set_active(true);
        }
        density_group.append(&btn);
    }
    density_row.append(&density_label);
    density_row.append(&density_group);
    container.append(&density_row);

    // Theme Mode segmented control
    let scheme_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    scheme_row.add_css_class("jwm-view-popover-section");
    let scheme_label = gtk::Label::new(Some("外观主题"));
    scheme_label.add_css_class("dim-label");
    scheme_label.set_xalign(0.0);
    scheme_label.set_hexpand(true);
    let scheme_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    scheme_group.set_widget_name("jwm-files-scheme-controls");
    scheme_group.add_css_class("jwm-segmented-control");
    let mut scheme_leader: Option<gtk::ToggleButton> = None;
    let active_scheme = crate::browser_chrome::current_color_scheme();
    for (variant, key, title) in crate::browser_chrome::ColorScheme::ALL {
        let btn = gtk::ToggleButton::with_label(title);
        btn.set_widget_name(&format!("jwm-files-scheme-{key}"));
        btn.set_action_name(Some("win.color-scheme"));
        btn.set_action_target_value(Some(&key.to_variant()));
        if let Some(leader) = &scheme_leader {
            btn.set_group(Some(leader));
        } else {
            scheme_leader = Some(btn.clone());
        }
        if variant == active_scheme {
            btn.set_active(true);
        }
        scheme_group.append(&btn);
    }
    scheme_row.append(&scheme_label);
    scheme_row.append(&scheme_group);
    container.append(&scheme_row);

    let menu = gio::Menu::new();
    let item = gio::MenuItem::new(None, None);
    item.set_attribute_value("custom", Some(&"view-switches".to_variant()));
    menu.append_item(&item);
    let preferences = gio::Menu::new();
    primary_list::append_menu(&preferences);
    preferences.append(Some("显示图片缩略图"), Some("win.grid-thumbnails"));
    menu.append_section(None, &preferences);
    let layout = gio::Menu::new();
    layout.append(Some("命令面板（Ctrl+K）"), Some("win.command-palette"));
    layout.append(
        Some("预览与详情侧栏（Alt+P）"),
        Some("win.toggle-inspector"),
    );
    layout.append(Some("目录对照栏（F3）"), Some("win.comparison-pane"));
    layout.append(Some("知识库（Alt+K）"), Some("win.knowledge"));
    layout.append(Some("显示侧栏（F9）"), Some("win.show-sidebar"));
    menu.append_section(None, &layout);

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    assert!(popover.add_child(&container, "view-switches"));
    for toggle in [&list, icons] {
        let weak = popover.downgrade();
        toggle.connect_clicked(move |_| {
            if let Some(popover) = weak.upgrade() {
                popover.popdown();
            }
        });
    }
    let button = gtk::MenuButton::builder()
        .label("视图")
        .tooltip_text("切换视图、排序和显示选项")
        .popover(&popover)
        .build();
    button.set_widget_name("jwm-files-view-menu");
    (button, zoom_reset)
}

impl Toolbar {
    pub(super) fn new(show_hidden: bool, show_icons: bool) -> Self {
        let container = gtk::Box::builder()
            .spacing(6)
            .accessible_role(gtk::AccessibleRole::Toolbar)
            .build();
        container.set_widget_name("jwm-files-toolbar");
        crate::browser_chrome::accessible_text(&container, "文件浏览", None);

        let sidebar = gtk::ToggleButton::new();
        sidebar.set_widget_name("jwm-files-sidebar-toggle");
        sidebar.set_icon_name("sidebar-show-symbolic");
        sidebar.set_action_name(Some("win.show-sidebar"));
        sidebar.set_tooltip_text(Some("显示或隐藏侧栏（F9）"));
        crate::browser_chrome::accessible_text(&sidebar, "显示或隐藏侧栏", Some("F9"));
        container.append(&sidebar);

        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        navigation.add_css_class("jwm-toolbar-group");
        let history = navigation_history::button();
        history.set_icon_name("document-open-recent-symbolic");
        crate::browser_chrome::accessible_text(&history, "目录历史", Some("Alt+↓"));
        navigation.append(&command(
            "go-previous-symbolic",
            "win.back",
            "后退",
            "Alt+←",
        ));
        navigation.append(&command("go-next-symbolic", "win.forward", "前进", "Alt+→"));
        navigation.append(&history);
        navigation.append(&command("go-up-symbolic", "win.up", "上一级", "Alt+↑"));
        container.append(&navigation);

        let address = gtk::Entry::builder()
            .hexpand(true)
            .width_chars(4)
            .placeholder_text("输入目录路径或远程地址")
            .tooltip_text("输入目录路径或远程地址（Ctrl+L）")
            .build();
        let location_bar = gtk::Stack::builder()
            .hexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(true)
            .build();
        location_bar.set_widget_name("jwm-files-location-bar");
        location_bar.add_named(&address, Some("entry"));
        container.append(&location_bar);

        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        tools.add_css_class("jwm-toolbar-group");
        tools.append(&command(
            "edit-find-symbolic",
            "win.find-in-folder",
            "在当前目录查找",
            "Ctrl+F",
        ));
        let recursive_search = gtk::Button::with_label("搜子目录");
        recursive_search.set_action_name(Some("win.search-subdirectories"));
        recursive_search.set_tooltip_text(Some("查找子目录文件名（Ctrl+Shift+F）"));
        crate::browser_chrome::accessible_text(
            &recursive_search,
            "搜子目录",
            Some("查找子目录文件名（Ctrl+Shift+F）"),
        );
        recursive_search.set_widget_name("jwm-files-find-recursive");
        tools.append(&recursive_search);
        tools.append(&command(
            "folder-new-symbolic",
            "win.new-folder",
            "新建文件夹",
            "Ctrl+Shift+N",
        ));
        tools.append(&command(
            "view-refresh-symbolic",
            "win.refresh",
            "刷新",
            "F5",
        ));
        container.append(&tools);

        let workspace_tools = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        workspace_tools.add_css_class("jwm-toolbar-group");
        let palette = command(
            "system-run-symbolic",
            "win.command-palette",
            "命令面板",
            "Ctrl+K",
        );
        palette.set_widget_name("jwm-files-command-palette-button");
        workspace_tools.append(&palette);
        let dual_pane = gtk::ToggleButton::new();
        dual_pane.set_widget_name("jwm-files-dual-pane-toggle");
        dual_pane.set_icon_name("view-dual-symbolic");
        dual_pane.set_action_name(Some("win.comparison-pane"));
        dual_pane.set_tooltip_text(Some("目录对照 / 双栏（F3）"));
        crate::browser_chrome::accessible_text(&dual_pane, "目录对照栏", Some("F3"));
        workspace_tools.append(&dual_pane);
        let inspector = gtk::ToggleButton::new();
        inspector.set_widget_name("jwm-files-inspector-toggle");
        inspector.set_icon_name("document-properties-symbolic");
        inspector.set_action_name(Some("win.toggle-inspector"));
        inspector.set_tooltip_text(Some("预览与详情侧栏（Alt+P）"));
        crate::browser_chrome::accessible_text(&inspector, "预览与详情侧栏", Some("Alt+P"));
        workspace_tools.append(&inspector);
        container.append(&workspace_tools);

        let knowledge = gtk::Button::with_label("知识库");
        knowledge.set_action_name(Some("win.knowledge"));
        crate::browser_chrome::accessible_text(&knowledge, "知识库模式", Some("Alt+K"));
        knowledge.set_tooltip_text(Some("将当前目录加入知识库并切换到知识库模式（Alt+K）"));
        knowledge.set_widget_name("jwm-files-knowledge-button");
        container.append(&knowledge);

        let task_center = gtk::MenuButton::builder()
            .icon_name("emblem-synchronizing-symbolic")
            .tooltip_text("任务与操作中心（查看传输进度、撤销/重做与最近记录）")
            .build();
        task_center.set_widget_name("jwm-files-task-center");
        crate::browser_chrome::accessible_text(
            &task_center,
            "任务与操作中心",
            Some("查看传输进度、撤销/重做与最近记录"),
        );
        container.append(&task_center);

        let hidden = gtk::ToggleButton::with_label("隐藏项");
        hidden.set_tooltip_text(Some("显示隐藏文件和文件夹（Ctrl+H）"));
        hidden.set_active(show_hidden);
        let view_toggle = gtk::ToggleButton::with_label("图标");
        view_toggle.set_active(show_icons);
        view_toggle.set_tooltip_text(Some("图标视图（Ctrl+2）"));
        let (view_menu_button, zoom_reset) = view_menu(&hidden, &view_toggle);
        container.append(&view_menu_button);
        let file_actions = gtk::MenuButton::builder()
            .label("操作")
            .tooltip_text("文件、标签页和工具")
            .build();
        container.append(&file_actions);
        Self {
            container,
            location_bar,
            address,
            history,
            task_center,
            file_actions,
            hidden,
            view_toggle,
            zoom_reset,
        }
    }
}

pub(super) fn sync_navigation(window: &gtk::ApplicationWindow, navigation: &Navigation) {
    for (name, enabled) in [
        ("back", navigation.back().is_some()),
        ("forward", navigation.forward().is_some()),
    ] {
        if let Some(action) = window
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_enabled(enabled);
        }
    }
}
