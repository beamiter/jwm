//! Run alone on a private GTK display. JWM_AI_SETTINGS_TEST_DISPLAY must equal
//! DISPLAY. JWM_AI_SETTINGS_TEST_ROOT and XDG_CONFIG_HOME must name the same
//! nonexistent direct child of the system temporary directory, with a basename
//! beginning "jwm-ai-settings-". The test creates and owns that directory.
use super::*;
use std::{
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    time::{Duration, Instant},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(descendants(&widget));
    }
    found
}

fn named<T: IsA<gtk::Widget>>(window: &gtk::Window, name: &str) -> T {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .and_then(|widget| widget.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn button(window: &gtk::Window, label: &str) -> gtk::Button {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some(label))
        .unwrap_or_else(|| panic!("missing button {label}"))
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "GTK AI settings timed out");
        for _ in 0..32 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn settings(parent: &gtk::Window) -> gtk::Window {
    open_dialog(parent);
    let find = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| {
                window.widget_name() == "jwm-knowledge-ai-settings" && window.is_mapped()
            })
    };
    until(|| find().is_some());
    find().unwrap()
}

#[test]
#[ignore = "requires its own process, private display and explicit isolated XDG environment"]
fn native_ai_settings_validate_reset_cancel_and_save_without_scanning() {
    let root = PathBuf::from(std::env::var_os("JWM_AI_SETTINGS_TEST_ROOT").expect("isolated root"));
    assert_eq!(
        std::env::var_os("XDG_CONFIG_HOME"),
        Some(root.clone().into_os_string()),
        "refuse to use the user's configuration"
    );
    assert!(root.is_absolute());
    assert_eq!(
        root.parent().unwrap().canonicalize().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("jwm-ai-settings-")
    );
    let private_display = std::env::var("JWM_AI_SETTINGS_TEST_DISPLAY").expect("private display");
    assert!(!private_display.is_empty());
    assert_eq!(std::env::var("DISPLAY").unwrap(), private_display);
    assert_eq!(std::env::var("GDK_BACKEND").unwrap(), "x11");
    // create, rather than create_all, refuses an existing directory or symlink.
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let fixture = Fixture(root);
    assert_eq!(
        glib::user_config_dir(),
        fixture.0,
        "GLib cached another XDG root"
    );
    assert_eq!(config_path(), fixture.0.join("jwm-files/knowledge-ai.json"));
    gtk::init().unwrap();
    let parent = gtk::Window::builder()
        .title("AI settings acceptance")
        .build();
    parent.present();
    let dialog = settings(&parent);
    let port: gtk::Entry = named(&dialog, "jwm-knowledge-ai-port");
    let scan: gtk::Button = named(&dialog, "jwm-knowledge-ai-scan");
    let save: gtk::Button = named(&dialog, "jwm-knowledge-ai-save");
    let strict: gtk::ToggleButton = named(&dialog, "jwm-knowledge-ai-mode-strict");
    let synthesis: gtk::ToggleButton = named(&dialog, "jwm-knowledge-ai-mode-synthesis");
    assert!(strict.is_active());
    for invalid in ["", "0", "65536", "114340", "bad"] {
        port.set_text(invalid);
        assert!(!scan.is_sensitive());
        assert!(!save.is_sensitive());
        assert!(port.has_css_class("error"));
    }
    port.set_text("11435");
    assert!(scan.is_sensitive() && save.is_sensitive());
    assert!(!port.has_css_class("error"));
    synthesis.set_active(true);
    assert!(synthesis.is_active() && !strict.is_active());
    button(&dialog, "恢复默认").emit_clicked();
    assert_eq!(port.text().as_str(), DEFAULT_PORT.to_string());
    assert!(strict.is_active() && !synthesis.is_active());
    assert!(!config_path().exists(), "reset must remain an unsaved edit");
    port.set_text("11435");
    synthesis.set_active(true);
    button(&dialog, "取消").emit_clicked();
    until(|| !dialog.is_visible());
    assert!(!config_path().exists(), "cancel must not persist edits");

    let dialog = settings(&parent);
    let port: gtk::Entry = named(&dialog, "jwm-knowledge-ai-port");
    let synthesis: gtk::ToggleButton = named(&dialog, "jwm-knowledge-ai-mode-synthesis");
    port.set_text("11435");
    synthesis.set_active(true);
    named::<gtk::Button>(&dialog, "jwm-knowledge-ai-save").emit_clicked();
    until(|| !dialog.is_visible());
    let expected = KnowledgeAiConfig {
        port: 11435,
        default_synthesis: true,
        ..KnowledgeAiConfig::default()
    };
    assert_eq!(load_from(&config_path()), expected);
    assert_eq!(
        fs::metadata(config_path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    parent.destroy();
}
