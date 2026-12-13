use super::*;

#[test]
#[ignore = "requires isolated GTK/XDG for persisted media preference"]
fn native_whole_loop_remembers_only_user_changes_across_sources() {
    let data = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let home = data.join("loop-home");
    std::fs::create_dir(&home).unwrap();
    let state = std::path::PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
    assert!(state.starts_with("/tmp"));
    crate::view_preferences::initialize_for_test(Some(home.clone()), Some(state.clone()));
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MediaLoopPersistence")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::view_preferences::remember_media_loop(&app, false);
    let window = gtk::ApplicationWindow::builder().application(&app).build();
    let pane = Pane::new();
    window.set_child(Some(pane.widget()));
    window.present();
    let first: Stream = glib::Object::new();
    pane.set_stream(Some(&first));
    assert!(!first.is_loop());
    pane.whole.set_active(true);
    assert!(first.is_loop());
    assert!(crate::view_preferences::media_loop());
    pane.start.set(Some(100));
    pane.end.set(Some(10000));
    pane.ab.set_active(true);
    assert!(!pane.whole.is_active());
    assert!(
        crate::view_preferences::media_loop(),
        "A–B mode must not overwrite whole-loop preference"
    );
    pane.clear();
    assert!(
        !first.is_loop(),
        "old stream is stopped independently of remembered choice"
    );
    assert!(crate::view_preferences::media_loop());
    flush();
    crate::view_preferences::initialize_for_test(Some(home.clone()), Some(state.clone()));
    assert!(
        crate::view_preferences::media_loop(),
        "whole-loop survives loading persisted profile"
    );
    let second: Stream = glib::Object::new();
    pane.set_stream(Some(&second));
    assert!(
        second.is_loop() && pane.whole.is_active(),
        "new source inherits explicit choice"
    );
    pane.suspend();
    assert!(!second.is_loop());
    let replacement: Stream = glib::Object::new();
    pane.replace_stream(&replacement);
    assert!(
        replacement.is_loop() && crate::view_preferences::media_loop(),
        "decoder replacement preserves preference and active state"
    );
    pane.set_whole(false);
    assert!(
        crate::view_preferences::media_loop(),
        "internal whole toggle must not persist"
    );
    pane.set_whole(true);
    pane.whole.set_active(false);
    assert!(
        !crate::view_preferences::media_loop(),
        "explicit user off is persisted"
    );
    pane.clear();
    flush();
    crate::view_preferences::initialize_for_test(Some(home), Some(state));
    window.set_child(None::<&gtk::Widget>);
    let reopened = Pane::new();
    window.set_child(Some(reopened.widget()));
    let last: Stream = glib::Object::new();
    reopened.set_stream(Some(&last));
    assert!(!last.is_loop() && !reopened.whole.is_active());
    reopened.clear();
    window.close();
}

fn flush() {
    let started = std::time::Instant::now();
    while !crate::view_preferences::is_idle() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "preference writer completes"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
}
