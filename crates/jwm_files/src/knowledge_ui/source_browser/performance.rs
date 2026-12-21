//! Opt-in GTK timing probe. Use a private XDG profile and optionally a real source.
use super::*;
use std::{fs, time::Instant};

#[test]
#[ignore = "requires GTK and isolated XDG directories"]
fn native_large_source_interactions() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    let source = std::env::var_os("JWM_KNOWLEDGE_BENCH_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let source = data.join("many-sources");
            fs::create_dir_all(&source).unwrap();
            for i in 0..=DEFER_FILTER_AT {
                fs::write(source.join(format!("report-{i:04}.txt")), "report").unwrap();
            }
            source
        });
    gtk::init().unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Bench").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
    store
        .allow_root(space, &source, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LargeSourceProbe")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &source,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    use std::{cell::Cell, rc::Rc};
    super::tests::wait(|| window.is_mapped() && window.frame_clock().is_some());
    let clock = window.frame_clock().unwrap();
    let ordinary = Rc::new(Cell::new(false));
    let ordinary_handler = clock.connect_after_paint({
        let ordinary = ordinary.clone();
        move |_| ordinary.set(true)
    });
    // Request only the *unmeasured* baseline frame. The actual toggle and
    // catalog publication must schedule their own visible frames.
    window.queue_draw();
    super::tests::wait(|| ordinary.get());
    clock.disconnect(ordinary_handler);

    let shell_frame = Rc::new(Cell::new(None::<Instant>));
    let catalog_frame = Rc::new(Cell::new(None::<Instant>));
    let marker = clock.connect_after_paint({
        let window = window.clone();
        let shell_frame = shell_frame.clone();
        let catalog_frame = catalog_frame.clone();
        move |_| {
            let named = |name| super::tests::named(window.upcast_ref(), name);
            if shell_frame.get().is_none()
                && named("jwm-knowledge-source-filter").is_some_and(|w| w.is_mapped())
            {
                shell_frame.set(Some(Instant::now()));
            }
            if catalog_frame.get().is_none()
                && named("jwm-knowledge-source-files")
                    .and_then(|w| w.downcast::<gtk::ListBox>().ok())
                    .is_some_and(|list| {
                        list.is_mapped() && list.row_at_index(PAGE_SIZE as i32 - 1).is_some()
                    })
                && named("jwm-knowledge-source-next-page")
                    .is_some_and(|w| w.is_mapped() && w.is_sensitive())
            {
                catalog_frame.set(Some(Instant::now()));
            }
        }
    });
    let start = Instant::now();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let find = |name| super::tests::named(window.upcast_ref(), name).unwrap();
    let list = find("jwm-knowledge-source-files")
        .downcast::<gtk::ListBox>()
        .unwrap();
    let filter = find("jwm-knowledge-source-filter")
        .downcast::<gtk::Entry>()
        .unwrap();
    let summary = find("jwm-knowledge-source-summary")
        .downcast::<gtk::Label>()
        .unwrap();
    let next = find("jwm-knowledge-source-next-page")
        .downcast::<gtk::Button>()
        .unwrap();
    let prev = find("jwm-knowledge-source-previous-page")
        .downcast::<gtk::Button>()
        .unwrap();
    let step = find("jwm-knowledge-source-tools")
        .first_child()
        .unwrap()
        .next_sibling()
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    super::tests::wait(|| list.row_at_index(PAGE_SIZE as i32 - 1).is_some() && next.is_sensitive());
    let catalog_state = start.elapsed();
    super::tests::wait(|| shell_frame.get().is_some() && catalog_frame.get().is_some());
    clock.disconnect(marker);
    let shell = shell_frame.get().unwrap() - start;
    let catalog = catalog_frame.get().unwrap() - start;
    assert!(shell <= catalog);
    eprintln!(
        "KNOWLEDGE_PAINT shell_ms={:.3} catalog_ms={:.3} observed_state_ms={:.3} backend={:?} {}",
        shell.as_secs_f64() * 1000.,
        catalog.as_secs_f64() * 1000.,
        catalog_state.as_secs_f64() * 1000.,
        std::env::var("GDK_BACKEND").unwrap(),
        summary.text(),
    );

    // Measure the synchronous GTK handler separately from preview I/O.
    let measure = |label: &str, action: &mut dyn FnMut()| {
        let mut elapsed = Vec::new();
        for _ in 0..8 {
            let start = Instant::now();
            action();
            elapsed.push(start.elapsed());
        }
        elapsed.sort();
        eprintln!(
            "{label} median {:?}, slowest {:?}",
            (elapsed[3] + elapsed[4]) / 2,
            elapsed[7]
        );
    };
    measure("page", &mut || {
        if prev.is_sensitive() {
            prev.emit_clicked()
        } else {
            next.emit_clicked()
        }
    });
    let first = list.row_at_index(0).unwrap();
    measure("step", &mut || step.emit_clicked());
    assert_eq!(list.selected_row().unwrap().index(), 8);
    assert_eq!(list.row_at_index(0).unwrap(), first);
    list.select_row(list.row_at_index(PAGE_SIZE as i32 - 1).as_ref());
    step.emit_clicked();
    assert!(prev.is_sensitive());
    assert_eq!(list.selected_row().unwrap().index(), 0);
    let backwards = find("jwm-knowledge-source-tools")
        .first_child()
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    backwards.emit_clicked();
    assert!(!prev.is_sensitive());
    assert_eq!(list.selected_row().unwrap().index(), PAGE_SIZE as i32 - 1);
    let query = jwm_knowledge::markdown::new_id().unwrap();
    let start = Instant::now();
    for n in 1..=10 {
        filter.set_text(&query[..n]);
    }
    let input = start.elapsed();
    super::tests::wait(|| list.row_at_index(0).is_none());
    eprintln!(
        "typing handlers {input:?}, empty results after {:?}",
        start.elapsed()
    );
    filter.set_text("");
    super::tests::wait(|| list.row_at_index(0).is_some());
    assert!(!prev.is_sensitive());
    let ai_panel = || super::tests::named(window.upcast_ref(), "jwm-knowledge-ai-panel");
    let toggle_ai = || {
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge-ai-panel", None).unwrap()
    };
    assert!(ai_panel().is_none(), "hidden AI widgets must not be constructed on first Knowledge entry");
    toggle_ai();
    super::tests::wait(|| ai_panel().is_some_and(|panel| panel.is_mapped()));
    let first_panel = ai_panel().unwrap();
    toggle_ai();
    super::tests::wait(|| !first_panel.is_mapped());
    toggle_ai();
    super::tests::wait(|| first_panel.is_mapped());
    assert_eq!(ai_panel().as_ref(), Some(&first_panel));
    toggle_ai();
    super::tests::wait(|| !first_panel.is_mapped());
    eprintln!("KNOWLEDGE_AI_LAZY constructed_on_action=true reused=true close_reopen=true");

    filter.set_text(&query);
    gtk::prelude::WidgetExt::activate_action(&window, "win.files-mode", None).unwrap();
    super::tests::wait(|| !filter.is_mapped());
    window.close();
}
