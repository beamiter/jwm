use super::{install_notifying, resource_tests::worker_resources};
use gtk4::{self as gtk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    fs,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {description}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires a private X11 display and an isolated test process"]
fn rapid_reopen_discards_pending_snapshots_and_releases_workers() {
    gtk::init().unwrap();
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        "GdkX11Display"
    );
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let config = std::env::temp_dir().join(format!("jwm-bookmark-{}-{nonce}", std::process::id()));
    fs::create_dir(&config).unwrap();
    let config = config.canonicalize().unwrap();
    let gtk_dir = config.join("gtk-3.0");
    fs::create_dir(&gtk_dir).unwrap();
    let replace = |data: &str| {
        let temp = gtk_dir.join("replacement");
        fs::write(&temp, data).unwrap();
        fs::rename(temp, gtk_dir.join("bookmarks")).unwrap();
    };

    // Each receipt is sent AFTER the real worker writes its mailbox and signals
    // GTK. Blocking on this channel deliberately leaves the GTK context idle.
    let (published, receipt) = mpsc::channel();
    let opened = Rc::new(RefCell::new(Vec::new()));
    let pane = install_notifying(
        config.clone(),
        {
            let opened = opened.clone();
            move |path| opened.borrow_mut().push(path)
        },
        move || {
            published.send(()).unwrap();
        },
    );
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let outside = gtk::Button::with_label("Outside");
    layout.append(&outside);
    layout.append(&pane);
    let window = gtk::Window::builder().child(&layout).build();
    window.present();
    until(|| window.is_mapped(), "window mapped");
    assert!(outside.grab_focus());
    let list = pane
        .child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap()
        .child()
        .and_downcast::<gtk::Viewport>()
        .unwrap()
        .child()
        .and_downcast::<gtk::Box>()
        .unwrap();
    // Warm up GTK's first frame, settings and accessibility machinery before
    // counting process-wide inotify and socket FDs.
    replace("file:///warmup\n");
    pane.set_expanded(true);
    receipt.recv_timeout(TIMEOUT).unwrap();
    until(
        || list.first_child().and_downcast::<gtk::Button>().is_some(),
        "warmup row rendered",
    );
    let painted = Rc::new(Cell::new(false));
    window.add_tick_callback({
        let painted = painted.clone();
        move |_, _| {
            painted.set(true);
            glib::ControlFlow::Break
        }
    });
    until(|| painted.get(), "first native frame");
    let retired = list.first_child().and_downcast::<gtk::Button>().unwrap();
    pane.set_expanded(false);
    // Deliver a retained widget's clicked signal directly so the assertion is
    // independent of when a particular GTK backend cancels a key activation.
    retired.emit_clicked();
    assert!(opened.borrow().is_empty());
    let resources = || worker_resources(&config);
    until(|| resources().0 == 0, "warmup worker exited");
    let baseline = resources();
    assert_eq!(baseline.3, 0, "warmup retained a bookmark source FD");
    {
        let _dir = fs::File::open(&gtk_dir).unwrap();
        let _file = fs::File::open(gtk_dir.join("bookmarks")).unwrap();
        assert_eq!(resources().3, 2, "fixture directory and file FDs visible");
    }
    let children = list.observe_children();
    let additions = Rc::new(RefCell::new(Vec::new()));
    children.connect_items_changed({
        let additions = additions.clone();
        move |children, start, _, added| {
            for i in start..start + added {
                if let Some(button) = children.item(i).and_downcast::<gtk::Button>() {
                    additions
                        .borrow_mut()
                        .push(button.tooltip_text().unwrap().to_string());
                }
            }
        }
    });
    for i in 0..12 {
        replace(&format!("file:///obsolete-{i}\n"));
        pane.set_expanded(true);
        receipt.recv_timeout(TIMEOUT).unwrap();
        pane.set_expanded(false);
    }
    let deadline = Instant::now() + TIMEOUT;
    while resources() != baseline {
        assert!(
            Instant::now() < deadline,
            "workers or FDs retained after collapse"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    replace("file:///superseded\n");
    pane.set_expanded(true);
    receipt.recv_timeout(TIMEOUT).unwrap();
    replace("file:///current Original\n");
    receipt.recv_timeout(TIMEOUT).unwrap();
    until(
        || !additions.borrow().is_empty(),
        "latest generation rendered",
    );
    assert_eq!(*additions.borrow(), ["/current"]);
    let current = list.first_child().and_downcast::<gtk::Button>().unwrap();
    assert!(retired.parent().is_none());
    retired.emit_clicked();
    assert!(opened.borrow().is_empty());
    assert!(outside.is_focus());
    let live = resources();
    assert!(live.0 > baseline.0 && live.1 > baseline.1 && live.2 >= baseline.2 + 2);

    // Changing a retained row's label and switching to a disambiguated layout
    // must preserve its button, its exact accessible location and its focus.
    assert!(current.grab_focus());
    replace("file:///current Same\nfile:///sibling Same\n");
    receipt.recv_timeout(TIMEOUT).unwrap();
    until(|| children.n_items() == 2, "two renamed rows");
    assert_eq!(
        list.first_child().and_downcast::<gtk::Button>().unwrap(),
        current
    );
    assert!(current.is_focus());
    super::assert_accessible(&current, "Same", "/current");
    current.emit_clicked();
    assert_eq!(opened.take(), [std::path::PathBuf::from("/current")]);
    assert!(outside.grab_focus());
    replace("file:///sibling Same\n");
    receipt.recv_timeout(TIMEOUT).unwrap();
    until(|| current.parent().is_none(), "removed row detached");
    current.emit_clicked();
    assert!(outside.is_focus());
    assert!(
        !additions
            .borrow()
            .iter()
            .any(|s| s.starts_with("/obsolete") || s == "/superseded")
    );

    // Keep the window mapped while dropping an expanded pane with a pending
    // publication. This isolates bookmark resources from display teardown.
    replace("file:///closed\n");
    receipt.recv_timeout(TIMEOUT).unwrap();
    let weak = pane.downgrade();
    layout.remove(&pane);
    drop(pane);
    until(|| weak.upgrade().is_none(), "expanded pane finalized");
    assert_eq!(
        receipt.recv_timeout(TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    until(
        || resources() == baseline,
        "bookmark threads and FDs released",
    );
    assert!(!additions.borrow().iter().any(|s| s == "/closed"));
    assert!(opened.borrow().is_empty());
    window.close();
    fs::remove_dir_all(config).unwrap();
}
