//! A nonempty, committed model has active GTK anchors. Refreshing that model
//! exercises different code from navigating into a large folder from empty.
use super::*;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

#[test]
#[ignore = "requires a private GTK display, HOME and XDG profile"]
fn native_large_reorder_keeps_rows_virtual_and_selection_exact() {
    let entries =
        std::env::var("JWM_FILE_BENCH_ENTRIES").map_or(10_000, |n| n.parse::<usize>().unwrap());
    assert!(matches!(entries, 10_000 | 100_000));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let raw = OsStr::from_bytes(b"entry-000018-\x80");
    let literal = OsStr::new(r"entry-000018-\x80");
    let replacement = OsStr::new("entry-000018-�");
    let name = |i| match i {
        17 => literal.to_owned(),
        18 => raw.to_owned(),
        19 => replacement.to_owned(),
        _ => format!("entry-{i:06}").into(),
    };
    for index in 0..entries {
        let file = fs::File::create_new(fixture.0.join(name(index))).unwrap();
        if index == entries - 1 {
            file.set_len(1024).unwrap();
        }
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.Reorder")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    open_window(
        &app,
        &fixture.0,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let list = primary_list(&window);
    wait_for(Duration::from_secs(20), || {
        list.is_mapped()
            && committed_rows(&list).is_some_and(|rows| rows.n_items() == entries as u32)
    });
    let model = committed_rows(&list).unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let action = |id, value: Option<&str>| {
        gtk::prelude::WidgetExt::activate_action(
            &window,
            id,
            value.map(|value| value.to_variant()).as_ref(),
        )
        .unwrap();
    };
    let clock = window.frame_clock().unwrap();
    let paint = || {
        let ready = Rc::new(Cell::new(false));
        let id = clock.connect_after_paint({
            let ready = ready.clone();
            move |_| ready.set(true)
        });
        window.queue_draw();
        until(|| ready.get());
        clock.disconnect(id);
    };
    paint();
    let middle = entries / 2;
    assert_eq!(model.native_name_at(18).as_deref(), Some(raw));
    assert!(selection.select_item(18, true));
    assert!(selection.select_item(middle as u32, false));
    let verify_selection = || {
        let mut selected = selection::positions(&selection.selection())
            .map(|index| model.native_name_at(index).unwrap())
            .collect::<Vec<_>>();
        selected.sort();
        assert_eq!(selected, [name(18), name(middle)]);
    };
    let measure = |label: &str, start: Instant, ready: &dyn Fn() -> bool| {
        let mut longest = Duration::ZERO;
        let context = glib::MainContext::default();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "timeout during {label}"
            );
            let before = Instant::now();
            if context.iteration(false) {
                longest = longest.max(before.elapsed());
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        paint();
        let created = model.created_rows();
        eprintln!(
            "refresh {label} entries={} rows={created} total_ms={:.3} longest_ms={:.3} displayed={}",
            model.n_items(),
            display_ms(start.elapsed()),
            display_ms(longest),
            model.rendered_rows()
        );
    };
    let peak_rows = Cell::new(0);
    let refresh = |label: &str, start: Instant, ready: &dyn Fn() -> bool| {
        measure(label, start, ready);
        peak_rows.set(peak_rows.get().max(model.created_rows()));
    };
    let check_order = |label: &str, start: Instant, expected: usize, first: usize| {
        refresh(label, start, &|| {
            model.n_items() == expected as u32 && model.native_name_at(0) == Some(name(first))
        });
        verify_selection();
    };
    for (mode, order, first) in [
        ("list", "name-desc", entries - 1),
        ("list", "name-asc", 0),
        ("grid", "name-desc", entries - 1),
        ("list", "name-asc", 0),
        ("list", "size-desc", entries - 1),
        ("list", "size-asc", 0),
    ] {
        action(
            if mode == "list" {
                "win.show-list"
            } else {
                "win.show-grid"
            },
            None,
        );
        until(|| list.is_mapped() == (mode == "list"));
        paint();
        let start = Instant::now();
        action("win.listing-order", Some(order));
        check_order(&format!("{mode}-{order}"), start, entries, first);
    }
    let watch = |label: &str, scroll: gtk::Adjustment, expected| {
        scroll.set_value(scroll.upper() * 0.55);
        paint();
        paint();
        let offset = scroll.value();
        assert!(offset > scroll.page_size());
        let retained = model.item(middle as u32).unwrap();
        let start = Instant::now();
        fs::File::create_new(fixture.0.join(format!("zz-{label}"))).unwrap();
        check_order(label, start, expected, 0);
        paint();
        paint();
        assert_eq!(
            model.item(middle as u32),
            Some(retained),
            "appending one file must not recreate an unaffected active row"
        );
        eprintln!("{label} scroll before={offset} after={}", scroll.value());
        assert!(
            (offset - scroll.value()).abs() < 64.,
            "watch reset the viewport"
        );
    };
    watch("watch-list", list.vadjustment().unwrap(), entries + 1);
    action("win.show-grid", None);
    let mut grid = None;
    until(|| {
        visit(window.upcast_ref(), &mut |widget| {
            if let Some(view) = widget.downcast_ref::<gtk::GridView>()
                && view.is_mapped()
                && view.model().and_downcast::<gtk::MultiSelection>().as_ref() == Some(&selection)
            {
                grid = Some(view.clone());
                return true;
            }
            false
        })
    });
    paint();
    let grid = grid.unwrap();
    assert!(grid.factory().is_some());
    watch("watch-grid", grid.vadjustment().unwrap(), entries + 2);

    // Keep the old inode alive under a different name. Neither that alias
    // nor its replacement at the original path may inherit the selection.
    fs::rename(fixture.0.join(raw), fixture.0.join("zz-original")).unwrap();
    fs::File::create_new(fixture.0.join(raw)).unwrap();
    wait_for(Duration::from_secs(20), || {
        model.n_items() == entries as u32 + 3
    });
    paint();
    assert_eq!(selection.selection().size(), 1);
    assert_eq!(
        model.native_name_at(selection.selection().minimum()),
        Some(name(middle))
    );
    // Repeat with an adjacent hard link so only a two-row splice is
    // needed. The following live row must move without changing identity.
    let old = model.item(middle as u32).unwrap();
    let following = model.item(middle as u32 + 1).unwrap();
    let path = fixture.0.join(name(middle));
    fs::hard_link(&path, fixture.0.join(format!("entry-{middle:06}-alias"))).unwrap();
    fs::remove_file(&path).unwrap();
    fs::File::create_new(&path).unwrap();
    wait_for(Duration::from_secs(20), || {
        model.n_items() == entries as u32 + 4
    });
    paint();
    assert!(selection.selection().is_empty());
    assert_ne!(model.item(middle as u32), Some(old));
    assert_eq!(model.item(middle as u32 + 2), Some(following));
    action("win.show-list", None);
    until(|| list.is_mapped());
    paint();
    let total = model.n_items() as u64;
    for (id, expected) in [
        ("win.select-all", total),
        ("win.invert-selection", 0),
        ("win.restore-selection", total),
        ("win.clear-selection", 0),
    ] {
        let before = model.created_rows();
        let rendered = model.rendered_rows();
        let start = Instant::now();
        action(id, None);
        let synchronous = start.elapsed();
        paint();
        assert_eq!(selection.selection().size(), expected);
        let displayed = model.rendered_rows() - rendered;
        eprintln!(
            "bulk {id} entries={total} rows={} total_ms={:.3} action_ms={:.3} displayed={displayed}",
            model.created_rows() - before,
            display_ms(start.elapsed()),
            display_ms(synchronous)
        );
        assert!(
            displayed < entries / 2,
            "bulk selection rendered off-screen rows"
        );
    }
    // Updating a large selection must keep the old native identities without
    // accidentally selecting a new first row or a replacement at an old name.
    action("win.select-all", None);
    paint();
    let count = total as u32;
    assert_eq!(selection.selection().size(), total);
    let restore = window
        .downcast_ref::<gtk::ApplicationWindow>()
        .unwrap()
        .lookup_action("restore-selection")
        .unwrap();
    let bulk_update =
        |label: &str, start: Instant, mask: &gtk::Bitset, ready: &dyn Fn() -> bool| {
            refresh(label, start, ready);
            assert!(
                selection.selection().equals(mask),
                "wrong selection after {label}"
            );
            assert!(!restore.is_enabled());
        };
    let first = fixture.0.join("00-first");
    let before = Instant::now();
    fs::File::create_new(&first).unwrap();
    let selected = gtk::Bitset::new_range(1, count);
    bulk_update("watch-all-insert", before, &selected, &|| {
        model.n_items() == count + 1
    });

    // The biggest file moves ahead of the three zz- entries. Keep the
    // unchanged rows, including the new unselected first row.
    let retained = model.item(middle as u32).unwrap();
    let before = Instant::now();
    action("win.listing-order", Some("name-asc"));
    measure("watch-all-order", before, &|| {
        model.native_name_at(count) == Some("zz-watch-list".into())
    });
    assert_eq!(model.item(middle as u32), Some(retained));
    assert!(model.created_rows() < entries / 2);
    assert!(model.rendered_rows() < entries / 2);
    assert!(selection.selection().equals(&selected));
    assert!(!restore.is_enabled());
    let replace = fixture.0.join(name(2));
    let before = Instant::now();
    fs::hard_link(&replace, fixture.0.join("entry-000002-alias")).unwrap();
    fs::remove_file(&replace).unwrap();
    fs::File::create_new(&replace).unwrap();
    selected.splice(3, 1, 2);
    bulk_update("watch-all-replace", before, &selected, &|| {
        model.n_items() == count + 2
    });
    let before = Instant::now();
    fs::remove_file(&first).unwrap();
    selected.splice(0, 1, 0);
    bulk_update("watch-all-delete", before, &selected, &|| {
        model.n_items() == count + 1
    });
    // Keep an item selected when only its own mtime changes. The handle
    // is deliberately opened read-only so a close-write event cannot help.
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    assert_eq!(model.native_name_at(4), Some(name(3)));
    let before = Instant::now();
    fs::File::open(fixture.0.join(name(3)))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    bulk_update("watch-all-update", before, &selected, &|| {
        model.snapshot().get(4).and_then(|entry| entry.modified) == Some(modified)
    });
    assert!(
        peak_rows.get() < entries / 2,
        "a refresh materialized off-screen rows across the directory"
    );
    // Reverse the entire list, including both excluded rows. GTK holds
    // an object per selected item but must not render off-screen labels.
    let last = model.n_items() - 1;
    let reversed = gtk::Bitset::new_empty();
    for position in crate::selection::positions(&selected) {
        reversed.add(last - position);
    }
    let before = Instant::now();
    action("win.listing-order", Some("name-desc"));
    measure("watch-all-reverse", before, &|| {
        model.native_name_at(0) == Some("zz-watch-list".into())
    });
    assert_eq!(model.native_name_at(last), Some(name(0)));
    assert!(selection.selection().equals(&reversed));
    assert!(model.rendered_rows() < entries / 2);
    assert!(!restore.is_enabled());
    window.close();
}
