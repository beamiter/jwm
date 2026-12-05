use gtk4::{self as gtk, prelude::*};

pub(super) struct EmptyFolder {
    pub(super) panel: gtk::Box,
    title: gtk::Label,
    show_hidden: gtk::Button,
}

impl EmptyFolder {
    pub(super) fn new(overlay: &gtk::Overlay, hidden: &gtk::ToggleButton) -> Self {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        panel.set_widget_name("jwm-files-empty-folder");
        panel.set_halign(gtk::Align::Center);
        panel.set_valign(gtk::Align::Center);
        panel.set_visible(false);

        let icon = gtk::Image::from_icon_name("folder-symbolic");
        icon.set_pixel_size(48);
        icon.add_css_class("dim-label");
        panel.append(&icon);
        let title = gtk::Label::new(None);
        title.add_css_class("title-3");
        title.set_margin_bottom(5);
        panel.append(&title);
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
        overlay.add_overlay(&panel);
        overlay.set_clip_overlay(&panel, true);
        Self {
            panel,
            title,
            show_hidden,
        }
    }

    pub(super) fn hide(&self) {
        self.panel.set_visible(false);
    }

    pub(super) fn show(&self, hidden_entries: usize) {
        if hidden_entries == 0 {
            self.title.set_text("此文件夹为空");
        } else {
            self.title
                .set_text(&format!("此文件夹只有 {hidden_entries} 个隐藏项"));
        }
        self.show_hidden.set_visible(hidden_entries > 0);
        self.panel.set_visible(true);
    }
}
