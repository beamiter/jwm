use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::path::{Path, PathBuf};

pub(super) fn style(window: &(impl IsA<gtk::Window> + IsA<gtk::Widget>)) {
    thread_local! {
        static STYLED: glib::WeakRef<gdk::Display> = glib::WeakRef::new();
    }
    window.add_css_class("jwm-browser");
    let display = gtk::prelude::WidgetExt::display(window);
    STYLED.with(|styled| {
        if styled.upgrade().as_ref() == Some(&display) {
            return;
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_data(include_str!("browser.css"));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        styled.set(Some(&display));
    });
}

pub(super) fn section_title(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .hexpand(true)
        .build();
    label.add_css_class("jwm-section-title");
    label
}

pub(super) fn places(locations: &[(&str, PathBuf)]) -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.add_css_class("navigation-sidebar");
    list.set_selection_mode(gtk::SelectionMode::None);
    for (name, path) in locations {
        let icon = match *name {
            "主目录" => "user-home-symbolic",
            "桌面" => "user-desktop-symbolic",
            "文档" => "folder-documents-symbolic",
            "下载" => "folder-download-symbolic",
            "图片" => "folder-pictures-symbolic",
            "音乐" => "folder-music-symbolic",
            "视频" => "folder-videos-symbolic",
            _ => "drive-harddisk-symbolic",
        };
        let item = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        item.append(&gtk::Image::from_icon_name(icon));
        item.append(&gtk::Label::new(Some(name)));
        item.set_tooltip_text(Some(&jwm_file_core::display_native_name(path.as_os_str())));
        list.append(&item);
    }
    list
}

pub(super) fn trash_shortcut() -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.append(&gtk::Image::from_icon_name("user-trash-symbolic"));
    let label = gtk::Label::new(Some("回收站"));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    row.append(&label);
    let button = gtk::Button::builder().child(&row).has_frame(false).build();
    button.set_widget_name("jwm-files-sidebar-trash");
    button.add_css_class("jwm-sidebar-action");
    button.set_action_name(Some("win.home-trash"));
    button.set_tooltip_text(Some("打开主目录回收站"));
    accessible_text(&button, "回收站", Some("打开主目录回收站"));
    button
}

pub(super) fn show_place(list: &gtk::ListBox, locations: &[(&str, PathBuf)], path: &Path) {
    // Highlight the most specific matching shortcut, even inside a subfolder.
    let active = locations
        .iter()
        .enumerate()
        .filter(|(_, (_, place))| path.starts_with(place))
        .max_by_key(|(_, (_, place))| place.components().count())
        .map(|(index, _)| index);
    for index in 0..locations.len() {
        if let Some(row) = list.row_at_index(index as i32) {
            if Some(index) == active {
                row.add_css_class("jwm-current-place");
            } else {
                row.remove_css_class("jwm-current-place");
            }
        }
    }
}

pub(super) fn accessible_text(
    widget: &impl IsA<gtk::Widget>,
    label: &str,
    description: Option<&str>,
) {
    use glib::translate::ToGlibPtr;
    use gtk4::ffi;

    // The high-level gtk-rs helper requires newer features than our GTK 4.0 floor.
    #[link(name = "gtk-4")]
    unsafe extern "C" {
        fn gtk_accessible_update_property_value(
            accessible: *mut ffi::GtkAccessible,
            number: std::ffi::c_int,
            properties: *mut ffi::GtkAccessibleProperty,
            values: *const glib::gobject_ffi::GValue,
        );
    }

    for (mut property, text) in [
        (ffi::GTK_ACCESSIBLE_PROPERTY_LABEL, Some(label)),
        (ffi::GTK_ACCESSIBLE_PROPERTY_DESCRIPTION, description),
    ] {
        let Some(text) = text else { continue };
        let value = text.to_value();
        // SAFETY: widget implements GtkAccessible; GTK borrows exactly one
        // typed string GValue and the matching property for the call.
        unsafe {
            gtk_accessible_update_property_value(
                widget.as_ref().as_ptr().cast(),
                1,
                &mut property,
                value.to_glib_none().0,
            );
        }
    }
}
