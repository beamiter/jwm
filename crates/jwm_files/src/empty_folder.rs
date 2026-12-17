use gtk4::{self as gtk, prelude::*};

pub(super) struct EmptyFolder {
    pub(super) panel: gtk::Box,
    title: gtk::Label,
    subtitle: gtk::Label,
    icon: gtk::Image,
    actions: gtk::Box,
    pub(super) clear_filter: gtk::Button,
    show_hidden: gtk::Button,
}

impl EmptyFolder {
    pub(super) fn new(overlay: &gtk::Overlay, hidden: &gtk::ToggleButton) -> Self {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.set_widget_name("jwm-files-empty-folder");
        panel.add_css_class("jwm-empty-card");
        panel.set_halign(gtk::Align::Center);
        panel.set_valign(gtk::Align::Center);
        panel.set_visible(false);

        let icon_badge = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        icon_badge.add_css_class("jwm-empty-icon-badge");
        icon_badge.set_halign(gtk::Align::Center);
        let icon = gtk::Image::from_icon_name("folder-symbolic");
        icon.set_pixel_size(36);
        icon_badge.append(&icon);
        panel.append(&icon_badge);

        let title = gtk::Label::new(None);
        title.add_css_class("title-3");
        panel.append(&title);

        let subtitle = gtk::Label::new(None);
        subtitle.add_css_class("dim-label");
        subtitle.set_justify(gtk::Justification::Center);
        subtitle.set_margin_bottom(4);
        panel.append(&subtitle);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::Center);
        let create = gtk::Button::with_label("新建文件夹");
        create.add_css_class("suggested-action");
        create.set_action_name(Some("win.new-folder"));
        actions.append(&create);
        let create_file = gtk::Button::with_label("新建文件");
        create_file.set_action_name(Some("win.new-file"));
        actions.append(&create_file);
        panel.append(&actions);

        let show_hidden = gtk::Button::with_label("显示隐藏项");
        show_hidden.add_css_class("flat");
        show_hidden.set_halign(gtk::Align::Center);
        let toggle = hidden.downgrade();
        show_hidden.connect_clicked(move |_| {
            if let Some(toggle) = toggle.upgrade() {
                toggle.set_active(true);
            }
        });
        panel.append(&show_hidden);

        let clear_filter = gtk::Button::with_label("清除筛选");
        clear_filter.set_widget_name("jwm-files-empty-clear-filter");
        clear_filter.add_css_class("suggested-action");
        clear_filter.set_halign(gtk::Align::Center);
        panel.append(&clear_filter);

        overlay.add_overlay(&panel);
        overlay.set_clip_overlay(&panel, true);
        Self {
            panel,
            title,
            subtitle,
            icon,
            actions,
            clear_filter,
            show_hidden,
        }
    }

    pub(super) fn hide(&self) {
        self.panel.set_visible(false);
    }

    pub(super) fn show_no_matches(&self) {
        self.icon.set_icon_name(Some("edit-find-symbolic"));
        self.title.set_text("没有符合条件的项目");
        self.subtitle.set_text("尝试修改关键字或清除当前筛选条件");
        self.actions.set_visible(false);
        self.show_hidden.set_visible(false);
        self.clear_filter.set_visible(true);
        self.panel.set_visible(true);
    }

    pub(super) fn show(&self, includes_hidden: bool) {
        self.icon.set_icon_name(Some("folder-symbolic"));
        self.actions.set_visible(true);
        self.clear_filter.set_visible(false);
        if includes_hidden {
            self.title.set_text("此文件夹为空");
            self.subtitle
                .set_text("拖入文件，或新建文件夹 / 空文件开始整理");
        } else {
            self.title.set_text("没有可见项目");
            self.subtitle
                .set_text("此目录可能包含隐藏文件，可切换显示隐藏项查看");
        }
        self.show_hidden.set_visible(!includes_hidden);
        self.panel.set_visible(true);
    }
}
