use super::*;
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pattern selection"
        );
        if !glib::MainContext::default().iteration(false) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn named<T: IsA<gtk::Widget>>(window: &gtk::Window, name: &str) -> T {
    let mut stack = vec![window.clone().upcast::<gtk::Widget>()];
    while let Some(widget) = stack.pop() {
        if widget.widget_name() == name {
            return widget.downcast().unwrap();
        }
        let mut next = widget.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            stack.push(child);
        }
    }
    panic!("missing widget: {name}");
}

struct Controls {
    dialog: gtk::Window,
    entry: gtk::Entry,
    apply: gtk::Button,
    case_check: gtk::CheckButton,
    mode: gtk::DropDown,
    info: gtk::Label,
}

impl Controls {
    fn open(app: &gtk::Application, window: &gtk::Window) -> Self {
        gtk::prelude::WidgetExt::activate_action(window, "win.select-by-pattern", None).unwrap();
        let dialog = || {
            app.windows()
                .into_iter()
                .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-select-pattern-dialog")
        };
        until(|| dialog().is_some());
        let dialog = dialog().unwrap();
        Self {
            entry: named(&dialog, "jwm-files-select-pattern-entry"),
            apply: named(&dialog, "jwm-files-select-pattern-apply"),
            case_check: named(&dialog, "jwm-files-select-pattern-case"),
            mode: named(&dialog, "jwm-files-select-pattern-mode"),
            info: named(&dialog, "jwm-files-select-pattern-count"),
            dialog,
        }
    }
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_pattern_selection_reuses_preview_and_rejects_stale_requests() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-pattern-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw = OsStr::from_bytes(b"raw-\x80");
    let literal = OsStr::new(r"raw-\x80");
    let star = OsStr::new("*sample.rs");
    let upper = OsStr::new("SECOND.RS");
    let guard = OsStr::new("guard.txt");
    for name in [raw, literal, star, upper, guard] {
        fs::write(source.join(name), b"item").unwrap();
    }
    fs::write(source.join(".hidden.rs"), b"hidden").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PatternSelection")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let list: gtk::ListView = named(&window, "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(|| model.n_items() == 5 && list.is_mapped());
    let selected = || {
        let mut picked = crate::selection::positions(&selection.selection())
            .map(|row| model.native_name_at(row).unwrap())
            .collect::<Vec<OsString>>();
        picked.sort();
        picked
    };

    // No dispatch between these edits. The first queued Enter must be retired
    // even if its worker has already finished by the next change.
    let panel = Controls::open(&app, &window);
    panel.entry.set_text("*");
    panel.entry.emit_activate();
    panel.entry.set_text(r"*.rs; raw-\x80");
    panel.entry.emit_activate();
    panel.case_check.set_active(true);
    until(|| panel.info.text() == "匹配 2 / 5 项");
    assert!(selection.selection().is_empty());
    assert!(panel.apply.is_sensitive());
    panel.apply.emit_clicked();
    // A completed preview is usable synchronously without a second job.
    assert_eq!(selected(), [star, raw]);
    until(|| !panel.dialog.is_visible());

    let panel = Controls::open(&app, &window);
    panel.mode.set_selected(1);
    panel.entry.set_text("*.rs");
    panel.entry.emit_activate();
    until(|| !panel.dialog.is_visible());
    assert_eq!(selected(), [star, upper, raw]);

    let panel = Controls::open(&app, &window);
    panel.mode.set_selected(2);
    panel.entry.set_text("*.rs,*.txt");
    panel.apply.emit_clicked();
    until(|| !panel.dialog.is_visible());
    assert_eq!(selected(), [raw]);

    let panel = Controls::open(&app, &window);
    panel.entry.set_text("*");
    panel.entry.emit_activate();
    let rank = (0..5)
        .find(|row| model.native_name_at(*row).as_deref() == Some(guard))
        .unwrap();
    selection.select_item(rank, true);
    until(|| panel.info.text().contains("选区已变化"));
    assert_eq!(selected(), [guard]);
    panel.entry.set_text("*.rs");
    panel.entry.emit_activate();
    panel.mode.set_selected(1);
    until(|| panel.info.text() == "匹配 2 / 5 项");
    assert_eq!(selected(), [guard]);

    // Same path, different tab. Neither a queued request nor a stale control
    // retained by the test may select anything in the replacement listing.
    panel.entry.set_text("*");
    panel.entry.emit_activate();
    gtk::prelude::WidgetExt::activate_action(&window, "win.new-tab", None).unwrap();
    until(|| !panel.dialog.is_visible() && model.n_items() == 5);
    selection.select_item(rank, true);
    panel.apply.emit_clicked();
    let next = Controls::open(&app, &window);
    next.entry.set_text("*");
    until(|| next.info.text() == "匹配 5 / 5 项");
    assert_eq!(selected(), [guard]);
    next.dialog.close();
    window.close();
}
