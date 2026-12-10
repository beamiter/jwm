use super::*;
use std::{fs, path::PathBuf};
#[test]
#[ignore = "requires isolated GTK and private loopback JWM_NATIVE_UNIFIED_SFTP fixture with motion.mp4"]
fn native_mixed_gallery_video_posters_hover_leave_page_and_revocation() {
    let remote = RemoteLocation::parse(&std::env::var("JWM_NATIVE_UNIFIED_SFTP").unwrap())
        .unwrap()
        .unwrap();
    let RemoteLocation::Sftp { server, path } = &remote else {
        unreachable!()
    };
    assert!(server.contains("@127.0.0.1:") && path.starts_with("/tmp"));
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let local = data.join("gallery-local-video");
    fs::create_dir(&local).unwrap();
    fs::copy(path.join("motion.mp4"), local.join("local-motion.mp4")).unwrap();
    let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
    let space = store
        .create_space("Mixed gallery video acceptance")
        .unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
    store
        .allow_root(space, &local, &identity.key_bytes())
        .unwrap();
    store.add_remote_source(space, &remote.uri()).unwrap();
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", true);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MixedVideoGalleryAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &local,
        &local,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1240, 900);
    window.activate_action("win.knowledge", None).unwrap();
    let root = window.upcast_ref::<gtk::Widget>();
    let locations: gtk::ComboBoxText = named(root, "jwm-knowledge-locations");
    wait(
        || locations.is_sensitive() && locations.active_id().as_deref() == Some("local"),
        "local initial view",
    );
    locations.set_active_id(Some("all"));
    let kind: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-kind");
    kind.set_active_id(Some("video"));
    let layout: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-layout");
    layout.set_active_id(Some("gallery"));
    let cards: gtk::FlowBox = named(root, "jwm-knowledge-unified-gallery");
    wait(
        || cards.is_mapped() && (0..).map_while(|i| cards.child_at_index(i)).count() == 2,
        "two mixed video cards",
    );
    let remote_poster: gtk::Picture =
        named(cards.upcast_ref(), "jwm-knowledge-unified-video-poster");
    let local_poster: gtk::Picture =
        named(cards.upcast_ref(), "jwm-knowledge-gallery-video-poster");
    wait(
        || remote_poster.paintable().is_some() && local_poster.paintable().is_some(),
        "real local and SSH frame posters",
    );
    let poster = remote_poster.paintable().unwrap();
    assert!(poster.intrinsic_width() > 0 && poster.intrinsic_height() > 0);
    let surface: gtk::Picture = named(cards.upcast_ref(), "jwm-knowledge-unified-video-hover");
    let visual = surface.parent().unwrap();
    let motion = visual
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .find_map(|c| c.downcast::<gtk::EventControllerMotion>().ok())
        .unwrap();
    motion.emit_by_name::<()>("enter", &[&2.0f64, &2.0f64]);
    wait(
        || {
            surface
                .paintable()
                .and_then(|p| p.downcast::<Stream>().ok())
                .is_some_and(|s| s.is_playing() && s.timestamp() > 200_000)
        },
        "SSH hover plays real frame stream",
    );
    let stream = surface.paintable().unwrap().downcast::<Stream>().unwrap();
    assert!(stream.is_muted());
    motion.emit_by_name::<()>("leave", &[]);
    wait(
        || !stream.is_playing() && surface.paintable().is_none(),
        "pointer leave stops and clears hover relay",
    );
    assert_eq!(remote_poster.paintable().as_ref(), Some(&poster));
    // A canceled pending hover must never publish after the pointer has left.
    motion.emit_by_name::<()>("enter", &[&2.0f64, &2.0f64]);
    motion.emit_by_name::<()>("leave", &[]);
    pump(Duration::from_millis(500));
    assert!(surface.paintable().is_none());
    motion.emit_by_name::<()>("enter", &[&2.0f64, &2.0f64]);
    wait(
        || {
            surface
                .paintable()
                .and_then(|p| p.downcast::<Stream>().ok())
                .is_some_and(|s| s.is_playing())
        },
        "hover can restart after cancellation",
    );
    let stream = surface.paintable().unwrap().downcast::<Stream>().unwrap();
    layout.set_active_id(Some("list"));
    wait(
        || !stream.is_playing() && surface.paintable().is_none(),
        "leaving gallery stops playback",
    );
    layout.set_active_id(Some("gallery"));
    wait(|| cards.is_mapped(), "gallery remapped");
    let surface: gtk::Picture = named(cards.upcast_ref(), "jwm-knowledge-unified-video-hover");
    let remote_poster: gtk::Picture =
        named(cards.upcast_ref(), "jwm-knowledge-unified-video-poster");
    let motion = surface
        .parent()
        .unwrap()
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .find_map(|c| c.downcast::<gtk::EventControllerMotion>().ok())
        .unwrap();
    motion.emit_by_name::<()>("enter", &[&2.0f64, &2.0f64]);
    wait(
        || {
            surface
                .paintable()
                .and_then(|p| p.downcast::<Stream>().ok())
                .is_some_and(|s| s.is_playing())
        },
        "hover resumes on remapped visible card",
    );
    let stream = surface.paintable().unwrap().downcast::<Stream>().unwrap();
    store.remove_remote_source(space, &remote.uri()).unwrap();
    wait(
        || {
            !stream.is_playing()
                && surface.paintable().is_none()
                && remote_poster.paintable().is_none()
        },
        "revoked grant stops playback and invalidates poster",
    );
    window.close();
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut out = vec![];
    let mut pending = vec![root.clone()];
    while let Some(w) = pending.pop() {
        let mut child = w.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            pending.push(c);
        }
        out.push(w);
    }
    out
}
fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find_map(|w| {
            (w.widget_name() == name)
                .then(|| w.downcast().ok())
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing {name}"))
}
fn wait(check: impl Fn() -> bool, message: &str) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(25) {
        pump(Duration::from_millis(10));
        if check() {
            return;
        }
    }
    panic!("{message}");
}
fn pump(duration: Duration) {
    let context = glib::MainContext::default();
    let start = Instant::now();
    while start.elapsed() < duration {
        while context.pending() {
            context.iteration(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
