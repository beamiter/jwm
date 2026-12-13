//! Black-box Ctrl+M benchmark. Keep this independent of the matcher and dialog internals.
use crate::{copy_ui, row_model::FileRowModel, selection};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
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
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for GTK");
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_micros(100));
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

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process with --nocapture"]
fn native_pattern_selection_timing() {
    const TOTAL: u32 = 10_000;
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-pattern-timing-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let mut code = Vec::new();
    let mut docs = Vec::new();
    for index in 0..TOTAL {
        let (extension, expected) = match index % 5 {
            0 => ("RS", &mut code),
            1 => ("py", &mut code),
            2 => ("pdf", &mut docs),
            3 => ("txt", &mut docs),
            _ => ("CSV", &mut docs),
        };
        let name = OsString::from(format!("sample-{index:05}.{extension}"));
        fs::File::create_new(source.join(&name)).unwrap();
        expected.push(name);
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PatternSelectionTiming")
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
    until(|| model.n_items() == TOTAL && list.is_mapped());
    let dialog = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-select-pattern-dialog")
    };
    for sample in 0..=8 {
        for (kind, pattern, expected) in [
            ("code", "*.rs, *.py, *.ts, *.js", &code),
            ("documents", "*.md, *.pdf, *.txt, *.csv", &docs),
        ] {
            gtk::prelude::WidgetExt::activate_action(&window, "win.select-by-pattern", None)
                .unwrap();
            until(|| dialog().is_some());
            let panel = dialog().unwrap();
            let entry: gtk::Entry = named(&panel, "jwm-files-select-pattern-entry");
            let info: gtk::Label = named(&panel, "jwm-files-select-pattern-count");
            let apply: gtk::Button = named(&panel, "jwm-files-select-pattern-apply");
            let count = expected.len();
            let ready = format!("匹配 {count} / {TOTAL} 项");
            let prior = selection.selection().copy();

            let start = Instant::now();
            entry.set_text(pattern);
            let edit = start.elapsed();
            until(|| info.text().as_str() == ready && apply.is_sensitive());
            let preview = start.elapsed();
            assert!(selection.selection().equals(&prior));

            let start = Instant::now();
            apply.emit_clicked();
            let applied = start.elapsed();
            assert_eq!(selection.selection().size(), count as u64);
            let mut actual = selection::positions(&selection.selection())
                .map(|row| model.native_name_at(row).unwrap())
                .collect::<Vec<_>>();
            actual.sort_unstable();
            assert_eq!(&actual, expected);
            until(|| !panel.is_visible());
            if sample != 0 {
                println!(
                    "select-pattern kind={kind} sample={sample} entries={TOTAL} matches={count} edit_us={} preview_us={} apply_us={} exact=1",
                    edit.as_micros(),
                    preview.as_micros(),
                    applied.as_micros()
                );
            }
        }
    }
    window.close();
}
