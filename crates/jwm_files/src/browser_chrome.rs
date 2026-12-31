use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum UiDensity {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}

impl UiDensity {
    pub(super) const ALL: [(Self, &'static str, &'static str); 3] = [
        (Self::Compact, "compact", "紧凑"),
        (Self::Comfortable, "comfortable", "舒适"),
        (Self::Spacious, "spacious", "宽松"),
    ];

    pub(super) fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find_map(|(density, candidate, _)| (candidate == key).then_some(density))
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Comfortable => "comfortable",
            Self::Spacious => "spacious",
        }
    }

    fn css_class(self) -> Option<&'static str> {
        match self {
            Self::Compact => Some("jwm-density-compact"),
            Self::Comfortable => None,
            Self::Spacious => Some("jwm-density-spacious"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ColorScheme {
    #[default]
    System,
    Light,
    Dark,
}

impl ColorScheme {
    pub(super) const ALL: [(Self, &'static str, &'static str); 3] = [
        (Self::System, "system", "系统"),
        (Self::Light, "light", "浅色"),
        (Self::Dark, "dark", "深色"),
    ];

    pub(super) fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find_map(|(scheme, candidate, _)| (candidate == key).then_some(scheme))
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedAppearance {
    #[serde(default)]
    density: UiDensity,
    #[serde(default)]
    color_scheme: ColorScheme,
}

thread_local! {
    static CURRENT_DENSITY: Cell<UiDensity> = const { Cell::new(UiDensity::Comfortable) };
    static CURRENT_SCHEME: Cell<ColorScheme> = const { Cell::new(ColorScheme::System) };
    static SYSTEM_PREFERS_DARK: Cell<Option<bool>> = const { Cell::new(None) };
    static APPEARANCE_FILE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

fn appearance_path() -> PathBuf {
    glib::user_config_dir()
        .join("jwm-files")
        .join("appearance.json")
}

fn read_appearance(path: &Path) -> Option<PersistedAppearance> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_appearance(path: &Path, prefs: PersistedAppearance) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(&prefs).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn save_current_appearance() {
    let path = APPEARANCE_FILE.with(|slot| slot.borrow().clone());
    let Some(path) = path else {
        return;
    };
    let prefs = PersistedAppearance {
        density: CURRENT_DENSITY.get(),
        color_scheme: CURRENT_SCHEME.get(),
    };
    let _ = write_appearance(&path, prefs);
}

pub(super) fn initialize_appearance() {
    let path = appearance_path();
    if let Some(prefs) = read_appearance(&path) {
        CURRENT_DENSITY.set(prefs.density);
        CURRENT_SCHEME.set(prefs.color_scheme);
        if prefs.color_scheme != ColorScheme::System
            && let Some(settings) = gtk::Settings::default()
        {
            let _ = SYSTEM_PREFERS_DARK.with(|slot| {
                *slot.get().get_or_insert_with(|| {
                    let initial = settings.is_gtk_application_prefer_dark_theme();
                    slot.set(Some(initial));
                    initial
                })
            });
            settings.set_gtk_application_prefer_dark_theme(prefs.color_scheme == ColorScheme::Dark);
        }
    }
    APPEARANCE_FILE.with(|slot| *slot.borrow_mut() = Some(path));
}

pub(super) fn current_density() -> UiDensity {
    CURRENT_DENSITY.get()
}

pub(super) fn current_color_scheme() -> ColorScheme {
    CURRENT_SCHEME.get()
}

pub(super) fn apply_density(window: &impl IsA<gtk::Widget>, density: UiDensity) {
    window.remove_css_class("jwm-density-compact");
    window.remove_css_class("jwm-density-spacious");
    if let Some(class) = density.css_class() {
        window.add_css_class(class);
    }
}

pub(super) fn set_density_global(app: &gtk::Application, density: UiDensity) {
    CURRENT_DENSITY.set(density);
    save_current_appearance();
    for window in app.windows() {
        if window.has_css_class("jwm-browser") {
            apply_density(&window, density);
        }
        if let Some(app_win) = window.downcast_ref::<gtk::ApplicationWindow>()
            && let Some(action) = app_win
                .lookup_action("ui-density")
                .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&density.key().to_variant());
        }
    }
}

pub(super) fn set_color_scheme_global(app: &gtk::Application, scheme: ColorScheme) {
    CURRENT_SCHEME.set(scheme);
    save_current_appearance();
    if let Some(settings) = gtk::Settings::default() {
        let baseline = SYSTEM_PREFERS_DARK.with(|slot| {
            *slot.get().get_or_insert_with(|| {
                let initial = settings.is_gtk_application_prefer_dark_theme();
                slot.set(Some(initial));
                initial
            })
        });
        let prefer_dark = match scheme {
            ColorScheme::System => baseline,
            ColorScheme::Light => false,
            ColorScheme::Dark => true,
        };
        settings.set_gtk_application_prefer_dark_theme(prefer_dark);
    }
    for window in app.windows() {
        if let Some(app_win) = window.downcast_ref::<gtk::ApplicationWindow>()
            && let Some(action) = app_win
                .lookup_action("color-scheme")
                .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&scheme.key().to_variant());
        }
    }
}

/// The browser and Knowledge menus bind to the same stateful window
/// actions. Distinct widget names let each menu be inspected independently.
pub(super) fn append_appearance_controls(container: &gtk::Box, prefix: &str) {
    container.append(&appearance_row(
        &format!("{prefix}-density"),
        "界面密度",
        "win.ui-density",
        current_density(),
        UiDensity::ALL,
    ));
    container.append(&appearance_row(
        &format!("{prefix}-scheme"),
        "外观主题",
        "win.color-scheme",
        current_color_scheme(),
        ColorScheme::ALL,
    ));
}

fn appearance_row<T: Eq, const N: usize>(
    id: &str,
    label: &str,
    action: &str,
    current: T,
    options: [(T, &str, &str); N],
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("jwm-view-popover-section");
    let caption = gtk::Label::new(Some(label));
    caption.set_xalign(0.);
    caption.set_hexpand(true);
    let buttons = options.map(|(variant, key, text)| {
        let button = gtk::ToggleButton::with_label(text);
        button.set_widget_name(&format!("{id}-{key}"));
        button.set_action_target_value(Some(&key.to_variant()));
        button.set_action_name(Some(action));
        button.set_active(variant == current);
        button
    });
    let group = jwm_content_ui::forms::segments(&buttons.iter().collect::<Vec<_>>());
    group.set_widget_name(&format!("{id}-controls"));
    caption.set_mnemonic_widget(buttons.first());
    row.append(&caption);
    row.append(&group);
    row
}

pub(super) fn install_appearance_actions(window: &gtk::ApplicationWindow) {
    let density = gio::SimpleAction::new_stateful(
        "ui-density",
        Some(glib::VariantTy::STRING),
        &current_density().key().to_variant(),
    );
    let app_for_density = window.application().map(|app| app.downgrade());
    let win_for_density = window.downgrade();
    density.connect_activate(move |action, parameter| {
        let Some(next) = parameter
            .and_then(glib::Variant::str)
            .and_then(UiDensity::from_key)
        else {
            return;
        };
        if let Some(app) = app_for_density.as_ref().and_then(glib::WeakRef::upgrade) {
            set_density_global(&app, next);
        } else if let Some(window) = win_for_density.upgrade() {
            CURRENT_DENSITY.set(next);
            apply_density(&window, next);
            action.set_state(&next.key().to_variant());
        }
    });
    window.add_action(&density);

    let scheme = gio::SimpleAction::new_stateful(
        "color-scheme",
        Some(glib::VariantTy::STRING),
        &current_color_scheme().key().to_variant(),
    );
    let app_for_scheme = window.application().map(|app| app.downgrade());
    scheme.connect_activate(move |action, parameter| {
        let Some(next) = parameter
            .and_then(glib::Variant::str)
            .and_then(ColorScheme::from_key)
        else {
            return;
        };
        if let Some(app) = app_for_scheme.as_ref().and_then(glib::WeakRef::upgrade) {
            set_color_scheme_global(&app, next);
        } else {
            CURRENT_SCHEME.set(next);
            action.set_state(&next.key().to_variant());
        }
    });
    window.add_action(&scheme);
}

pub(super) fn style(window: &(impl IsA<gtk::Window> + IsA<gtk::Widget>)) {
    thread_local! {
        static STYLED: glib::WeakRef<gdk::Display> = glib::WeakRef::new();
    }
    window.add_css_class("jwm-browser");
    apply_density(window, current_density());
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
    jwm_content_ui::theme_bridge::sync_display_from_jwm(window);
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
        let (icon, place_class) = match *name {
            "主目录" => ("user-home-symbolic", "jwm-place-home"),
            "桌面" => ("user-desktop-symbolic", "jwm-place-desktop"),
            "文档" => ("folder-documents-symbolic", "jwm-place-documents"),
            "下载" => ("folder-download-symbolic", "jwm-place-downloads"),
            "图片" => ("folder-pictures-symbolic", "jwm-place-pictures"),
            "音乐" => ("folder-music-symbolic", "jwm-place-music"),
            "视频" => ("folder-videos-symbolic", "jwm-place-videos"),
            _ => ("drive-harddisk-symbolic", "jwm-place-drive"),
        };
        let item = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let img = gtk::Image::from_icon_name(icon);
        img.add_css_class("jwm-place-icon");
        img.add_css_class(place_class);
        item.append(&img);
        item.append(&gtk::Label::new(Some(name)));
        item.set_tooltip_text(Some(&jwm_file_core::display_native_name(path.as_os_str())));
        list.append(&item);
    }
    list
}

pub(super) fn trash_shortcut() -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name("user-trash-symbolic");
    icon.add_css_class("jwm-place-icon");
    icon.add_css_class("jwm-place-trash");
    row.append(&icon);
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

pub(super) use jwm_content_ui::accessibility::set_text as accessible_text;

#[cfg(test)]
pub(super) fn assert_accessible_text(
    widget: &impl IsA<gtk::Widget>,
    label: &str,
    description: Option<&str>,
) {
    use gtk4::ffi;
    use std::ffi::{CString, c_char};

    #[link(name = "gtk-4")]
    unsafe extern "C" {
        fn gtk_test_accessible_check_property(
            accessible: *mut ffi::GtkAccessible,
            property: ffi::GtkAccessibleProperty,
            ...
        ) -> *mut c_char;
    }

    for (property, value) in [
        (ffi::GTK_ACCESSIBLE_PROPERTY_LABEL, Some(label)),
        (ffi::GTK_ACCESSIBLE_PROPERTY_DESCRIPTION, description),
    ] {
        let Some(value) = value else { continue };
        let value = CString::new(value).unwrap();
        // SAFETY: the widget implements GtkAccessible, and both properties
        // expect a live NUL-terminated string. A non-null diagnostic is owned.
        let failure: Option<glib::GString> = unsafe {
            glib::translate::from_glib_full(gtk_test_accessible_check_property(
                widget.as_ref().as_ptr().cast(),
                property,
                value.as_ptr(),
            ))
        };
        assert!(failure.is_none(), "GTK accessibility property: {failure:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_keys_roundtrip() {
        for (density, key, _) in UiDensity::ALL {
            assert_eq!(UiDensity::from_key(key), Some(density));
            assert_eq!(density.key(), key);
        }
        assert_eq!(UiDensity::from_key("unknown"), None);

        for (scheme, key, _) in ColorScheme::ALL {
            assert_eq!(ColorScheme::from_key(key), Some(scheme));
            assert_eq!(scheme.key(), key);
        }
        assert_eq!(ColorScheme::from_key("unknown"), None);
    }

    #[test]
    fn appearance_json_persists_and_reloads_atomically() {
        let dir = std::env::temp_dir().join(format!("jwm-appear-{}", std::process::id()));
        let path = dir.join("appearance.json");
        let saved = PersistedAppearance {
            density: UiDensity::Spacious,
            color_scheme: ColorScheme::Dark,
        };
        write_appearance(&path, saved).unwrap();
        assert_eq!(read_appearance(&path), Some(saved));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires a graphical display for GTK CSS provider"]
    fn browser_css_parses_without_errors_or_warnings() {
        gtk::init().unwrap();
        let errors = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let provider = gtk::CssProvider::new();
        {
            let errors = errors.clone();
            provider.connect_parsing_error(move |_, section, error| {
                errors.borrow_mut().push(format!(
                    "{}:{}: {}",
                    section.start_location().lines() + 1,
                    section.start_location().line_chars() + 1,
                    error
                ));
            });
        }
        provider.load_from_data(include_str!("browser.css"));
        assert!(
            errors.borrow().is_empty(),
            "browser.css reported GTK CSS parse diagnostics:\n{}",
            errors.borrow().join("\n")
        );
    }
}
