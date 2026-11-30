use crate::{copy_ui, row_model::FileRowModel, tabs::Tabs};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, DirectoryHandle, ListedDirectory};
use std::{
    cell::RefCell,
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn widgets(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(widgets(&widget));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "deferred tab reveal timed out: {why}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn selected(selection: &gtk::MultiSelection, model: &FileRowModel) -> HashSet<std::ffi::OsString> {
    crate::selection::positions(&selection.selection())
        .map(|row| model.native_name_at(row).unwrap())
        .collect()
}
fn active(window: &gtk::Window) -> u64 {
    widgets(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| {
            button.action_name().as_deref() == Some("win.activate-tab")
                && button.has_css_class("suggested-action")
        })
        .unwrap()
        .action_target_value()
        .unwrap()
        .get()
        .unwrap()
}
fn request(
    names: Vec<std::ffi::OsString>,
    reply: &Rc<RefCell<Option<Result<(), &'static str>>>>,
) -> crate::RevealRequest {
    let reply = reply.clone();
    crate::RevealRequest {
        names,
        indexed: None,
        expires: None,
        expected_selection: None,
        complete: Some(Box::new(move |result| {
            reply.replace(Some(result));
        })),
    }
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_reveal_checks_never_displayed_background_tabs_before_switching() {
    gtk::init().unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-reveal-deferred-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let origin = fixture.0.join("origin");
    let first = fixture.0.join(OsStr::from_bytes(b"first-\x80"));
    let second = fixture.0.join("second");
    for path in [&origin, &first, &second] {
        fs::create_dir(path).unwrap();
    }
    fs::write(origin.join("keep-origin"), b"origin").unwrap();
    fs::write(origin.join("other-origin"), b"origin").unwrap();
    let hidden = OsStr::from_bytes(b".wanted-\x80");
    let visible = OsStr::from_bytes(b"wanted-\x81");
    for name in [
        hidden,
        visible,
        OsStr::new(r".wanted-\x80"),
        OsStr::new(r"wanted-\x81"),
    ] {
        fs::write(first.join(name), b"original exact file").unwrap();
    }
    fs::write(second.join(hidden), b"old deferred file").unwrap();
    let parent = Arc::new(DirectoryHandle::open(&fixture.0).unwrap());
    let observe = |path: &Path| {
        ListedDirectory {
            parent: parent.clone(),
            path: path.to_owned(),
            identity: DirectoryHandle::open(path).unwrap().identity(),
        }
        .observe(&Cancellation::default())
        .unwrap()
    };
    let mut tabs = Tabs::new(origin.clone());
    let placeholder = tabs.active_id();
    assert!(tabs.insert_verified_block(origin.clone(), vec![observe(&first), observe(&second)]));
    assert!(tabs.detach(placeholder));
    let origin_id = tabs.active_id();
    let first_id = tabs.iter().find(|(_, path)| *path == first).unwrap().0;
    let second_id = tabs.iter().find(|(_, path)| *path == second).unwrap().0;
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DeferredRevealAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window_with_tabs(
        &app,
        tabs,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
        None,
    );
    let window = app.active_window().unwrap();
    let list = widgets(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|list| {
            list.model()
                .is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || {
            model.n_items() == 2
                && window.title().as_deref() == Some(&crate::browser_title(origin.as_os_str()))
        },
        "origin committed",
    );
    let keep = (0..model.n_items())
        .find(|row| model.native_name_at(*row).as_deref() == Some(OsStr::new("keep-origin")))
        .unwrap();
    selection.select_item(keep, true);
    assert!(list.grab_focus());
    let origin_selection = selected(&selection, &model);
    let count = app.windows().len();
    let reply = Rc::new(RefCell::new(None));
    let mut target = None;
    until(
        || {
            target = crate::reveal_windows::find_items(&app, &[&first])
                .pop()
                .flatten();
            target.is_some()
        },
        "first deferred tab available",
    );
    target.take().unwrap().submit(
        request(vec![hidden.to_owned(), visible.to_owned()], &reply),
        "",
    );
    until(
        || reply.borrow().is_some(),
        "first deferred reveal completed",
    );
    assert_eq!(*reply.borrow(), Some(Ok(())));
    assert_eq!(active(&window), first_id.action_parameter());
    assert_eq!(
        selected(&selection, &model),
        HashSet::from([hidden.to_owned(), visible.to_owned()])
    );
    assert_eq!(app.windows().len(), count);
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.activate-tab",
        Some(&origin_id.action_parameter().to_variant()),
    )
    .unwrap();
    until(
        || {
            active(&window) == origin_id.action_parameter()
                && selected(&selection, &model) == origin_selection
        },
        "origin selection restored",
    );
    let old_row = model.item(0).unwrap();
    let held = fixture.0.join("held-second");
    fs::rename(&second, &held).unwrap();
    fs::create_dir(&second).unwrap();
    fs::write(second.join(hidden), b"foreign same-name file").unwrap();
    for alias in [false, true] {
        if alias {
            fs::remove_dir_all(&second).unwrap();
            std::os::unix::fs::symlink(&held, &second).unwrap();
        }
        reply.take();
        until(
            || {
                target = crate::reveal_windows::find_items(&app, &[&second])
                    .pop()
                    .flatten();
                target.is_some()
            },
            "second still never displayed",
        );
        target
            .take()
            .unwrap()
            .submit(request(vec![hidden.to_owned()], &reply), "");
        until(
            || reply.borrow().is_some(),
            "replaced deferred reveal refused",
        );
        assert!(reply.borrow().as_ref().unwrap().is_err());
        assert_eq!(active(&window), origin_id.action_parameter());
        assert_ne!(active(&window), second_id.action_parameter());
        assert_eq!(
            window.title().as_deref(),
            Some(crate::browser_title(origin.as_os_str()).as_str())
        );
        assert_eq!(selected(&selection, &model), origin_selection);
        assert_eq!(model.item(0).unwrap(), old_row);
        assert_eq!(app.windows().len(), count);
    }
    println!(
        "Deferred background reveal selected exact native files only after verification; stale target preserved origin"
    );
    window.close();
}
