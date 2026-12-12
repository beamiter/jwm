use super::*;

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process with --nocapture"]
fn native_live_filter_timing() {
    const TOTAL: u32 = 10_000;
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let mut code = Vec::new();
    let mut docs = Vec::new();
    for index in 0..TOTAL {
        let (extension, expected) = match index % 5 {
            0 | 1 => ("rs", &mut code),
            _ => ("txt", &mut docs),
        };
        let name = OsString::from(format!("sample-{index:05}.{extension}"));
        fs::File::create_new(source.join(&name)).unwrap();
        expected.push(name);
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LiveFilterTiming")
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
    let (_, selection, model) = primary(&window);
    until(|| model.n_items() == TOTAL, "complete timing fixture");
    action(&window, "win.find-in-folder");
    let status: gtk::Label = named(&window, "jwm-files-folder-find-status");
    let code_chip: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-code");
    let docs_chip: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-documents");
    until(
        || code_chip.is_mapped() && docs_chip.is_mapped(),
        "filter chips mapped",
    );

    let context = glib::MainContext::default();
    for sample in 0..=8 {
        for (kind, chip, expected) in [
            ("code", &code_chip, &code),
            ("documents", &docs_chip, &docs),
        ] {
            assert!(!chip.is_active());
            let count = expected.len() as u32;
            let summary = format!("已筛选 {count} / {TOTAL} 项");
            let start = Instant::now();
            chip.set_active(true);
            let blocked = start.elapsed();
            // Return from the committing GTK callback before stopping the timer.
            // The shared until() sleeps 4 ms per poll, which would bias worker timings.
            while model.n_items() != count || status.text().as_str() != summary {
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "missing {summary}"
                );
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_micros(100));
                }
            }
            let usable = start.elapsed();
            assert_eq!(selection.n_items(), count);
            let mut actual = (0..count)
                .map(|row| model.native_name_at(row).unwrap())
                .collect::<Vec<_>>();
            actual.sort_unstable();
            assert_eq!(&actual, expected);
            if sample != 0 {
                println!(
                    "live-filter kind={kind} sample={sample} entries={TOTAL} matches={count} blocked_us={} usable_us={} exact=1",
                    blocked.as_micros(),
                    usable.as_micros()
                );
            }
        }
    }
    window.close();
}
