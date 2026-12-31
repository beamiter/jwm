use super::*;

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_comparison_filter_defers_enter_and_rejects_stale_projections() {
    assert!(matches!(
        std::env::var("GDK_BACKEND").as_deref(),
        Ok("x11" | "wayland")
    ));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let other = fixture.0.join("other");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&other).unwrap();
    let raw = OsStr::from_bytes(b"needle-\x80");
    let lookalike = OsStr::new("needle-�");
    let literal = OsStr::new("all: needle sample");
    for name in [raw, lookalike, literal] {
        fs::write(source.join(name), b"test").unwrap();
    }
    fs::write(other.join("other-needle"), b"second scan").unwrap();
    fs::write(other.join("other-hidden-by-filter"), b"not a result").unwrap();
    for i in 0..10_000 {
        fs::write(source.join(format!("bulk-{i:05}")), []).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ComparisonFilterAcceptance")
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
    let (left, left_selection, left_model) = primary(&window);
    until(|| left_model.n_items() == 10_003, "main listing committed");
    left_selection.select_item(1, true);
    let left_before = selected(&left_selection, &left_model);
    action(&window, "win.comparison-pane");
    let right: gtk::ListView = named(&window, "jwm-files-comparison-list");
    let selection = right.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status: gtk::Label = named(&window, "jwm-files-comparison-status");
    let toggle: gtk::ToggleButton = named(&window, "jwm-files-comparison-filter-toggle");
    let entry: gtk::SearchEntry = named(&window, "jwm-files-comparison-filter");
    let reload: gtk::Button = named(&window, "jwm-files-comparison-reload");
    let address: gtk::Entry = named(&window, "jwm-files-comparison-path-entry");
    until(
        || right.is_mapped() && model.n_items() == 10_003,
        "comparison listing",
    );
    let rank = (0..model.n_items())
        .find(|i| model.native_name_at(*i).as_deref() == Some(raw))
        .unwrap();
    selection.select_item(rank, true);
    toggle.set_active(true);
    until(|| entry.is_mapped(), "comparison filter mapped");
    let edit = |text: &str| {
        entry.set_text(text);
        entry.emit_by_name::<()>("search-changed", &[]);
    };
    let enter = || entry.emit_by_name::<()>("activate", &[]);
    let filtering = || status.text() == "正在筛选对照目录…";
    let has_only =
        |name: &OsStr| model.n_items() == 1 && model.native_name_at(0).as_deref() == Some(name);

    // A stale Enter may neither move focus nor select from an older projection.
    let (release, done) = find_in_folder::pause_next_query();
    edit("bulk");
    enter();
    assert!(filtering());
    assert_filter_busy(&right, true);
    assert_eq!(model.n_items(), 10_003);
    assert_eq!(selected(&selection, &model), [raw]);
    edit("needle-");
    until(
        || model.n_items() == 2,
        "new query overtook paused projection",
    );
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "stale projection finished");
    assert_filter_busy(&right, false);
    assert_eq!(selected(&selection, &model), [raw]);
    assert!(gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|w| w.is_ancestor(&entry)));

    // A literal prefix stays literal. A successful Enter should not steal
    // focus or selection after the user switches back to the main pane.
    let (release, done) = find_in_folder::pause_next_query();
    edit("all: needle");
    assert_eq!(
        model.n_items(),
        2,
        "replacing text retained the filtered projection"
    );
    assert_eq!(selected(&selection, &model), [raw]);
    enter();
    assert!(left.grab_focus());
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "literal query finished");
    until(|| has_only(literal), "literal prefix applied");
    assert!(!crate::comparison::has_focus(&window));
    assert!(selection.selection().is_empty());
    assert!(entry.grab_focus());
    entry.set_text("needle-");
    enter();
    until(
        || {
            model.n_items() == 2
                && selection.selection().size() == 1
                && gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|w| w.is_ancestor(&right))
        },
        "Enter applied the latest text before focusing a matching row",
    );
    let restored = selected(&selection, &model);

    // During a same-directory reload, retain the old projection and reject
    // the stale result even if the filter changes before GTK's debounce.
    let (release, done) = find_in_folder::pause_next_query();
    reload.emit_clicked();
    until(filtering, "reload projection paused");
    assert_filter_busy(&right, true);
    assert_eq!(selected(&selection, &model), restored);
    assert!(entry.grab_focus());
    entry.set_text("needle");
    enter();
    release.send(()).unwrap();
    until(
        || done.try_recv().is_ok(),
        "stale refresh projection finished",
    );
    until(
        || {
            model.n_items() == 3
                && !filtering()
                && gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|w| w.is_ancestor(&right))
        },
        "fresh projection after reload, with the latest Enter intent",
    );
    assert_eq!(selected(&selection, &model), restored);

    // A new directory has a separate row identity, even under the same text.
    let (release, done) = find_in_folder::pause_next_query();
    edit("needle-");
    assert!(filtering());
    assert!(right.grab_focus());
    action(&window, "win.location");
    until(|| address.is_mapped(), "comparison address mapped");
    address.set_text(other.to_str().unwrap());
    address.emit_activate();
    entry.set_text("needle");
    until(
        || has_only(OsStr::new("other-needle")),
        "new filtered directory committed",
    );
    release.send(()).unwrap();
    until(
        || done.try_recv().is_ok(),
        "stale directory projection finished",
    );
    assert!(selection.selection().is_empty());
    assert!(has_only(OsStr::new("other-needle")));

    let (release, done) = find_in_folder::pause_next_query();
    edit("hidden");
    assert_filter_busy(&right, true);
    toggle.set_active(false);
    assert_filter_busy(&right, false);
    assert_eq!(model.n_items(), 2);
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "hidden filter cancelled");
    assert_eq!(model.n_items(), 2);
    toggle.set_active(true);
    edit("needle");
    until(|| has_only(OsStr::new("other-needle")), "reopened filter");
    entry.set_text("");
    until(|| model.n_items() == 2, "ordinary clear restored all rows");
    edit(&"x".repeat(jwm_file_core::NameQuery::MAX_BYTES + 1));
    assert_eq!(model.n_items(), 0);
    assert!(status.text().contains("1024"));
    edit("needle");
    until(
        || has_only(OsStr::new("other-needle")),
        "recovered after long query",
    );

    // Superseding a scan after its worker has delivered the directory must
    // discard that directory's watch and uncommitted projection together.
    let (release, done) = find_in_folder::pause_next_query();
    reload.emit_clicked();
    until(filtering, "second reload projection paused");
    assert!(right.grab_focus());
    action(&window, "win.location");
    until(|| address.is_mapped(), "address mapped during reload");
    address.set_text(source.to_str().unwrap());
    address.emit_activate();
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "old reload cancelled");
    until(
        || model.n_items() == 3 && !filtering(),
        "replacement scan committed",
    );
    fs::write(source.join("new-needle"), b"new watcher").unwrap();
    until(
        || model.n_items() == 4 && !filtering(),
        "replacement scan watch active",
    );

    let (release, done) = find_in_folder::pause_next_query();
    edit("bulk");
    assert_eq!(
        model.n_items(),
        4,
        "replacement must not expose all 10,004 rows"
    );
    assert_filter_busy(&right, true);
    action(&window, "win.comparison-pane");
    assert_filter_busy(&right, false);
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "closed pane cancelled");
    assert!(!right.is_mapped());
    assert_eq!(model.n_items(), 4);
    assert_eq!(selected(&left_selection, &left_model), left_before);
    window.close();
}
