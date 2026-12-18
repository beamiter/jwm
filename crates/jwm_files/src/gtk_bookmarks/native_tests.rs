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

    // A shared tail must not hide the distinguishing part in the sidebar.
    let alpha = "/clients/Alpha/shared/reports/quarterly";
    let beta = "/clients/Beta/shared/reports/quarterly";
    replace(&format!("file://{alpha} Reports\nfile://{beta} Reports\n"));
    receipt.recv_timeout(TIMEOUT).unwrap();
    until(|| children.n_items() == 2, "two same-name long bookmarks");
    for (i, path, compact) in [(0, alpha, "/clients/Alpha/…"), (1, beta, "/clients/Beta/…")] {
        let button = children.item(i).and_downcast::<gtk::Button>().unwrap();
        let row = button.child().and_downcast::<gtk::Box>().unwrap();
        let location = row.last_child().and_downcast::<gtk::Label>().unwrap();
        assert_eq!(location.text().as_str(), compact);
        assert_eq!(button.tooltip_text().as_deref(), Some(path));
        super::assert_accessible(&button, "Reports", path);
        button.emit_clicked();
        assert_eq!(opened.take(), [std::path::PathBuf::from(path)]);
    }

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

#[test]
#[ignore = "requires a private X11 display and an isolated test process"]
fn bookmark_context_actions_rename_and_remove_exact_rows() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let config = std::env::temp_dir().join(format!(
        "jwm-native-bookmark-editor-{}-{nonce}",
        std::process::id()
    ));
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(config.join("gtk-3.0"))
        .unwrap();
    let file = config.join("gtk-3.0/bookmarks");
    let remote_source = "ssh://server/keep%20raw Remote\nsmb://server/keep Unsupported\n";
    let before = format!("file:///chosen Original\n{remote_source}");
    fs::write(&file, &before).unwrap();
    let opened = Rc::new(RefCell::new(Vec::new()));
    let pane =
        super::install_with_remote(config.clone(), |_| panic!("editing must not navigate"), {
            let opened = opened.clone();
            move |location| opened.borrow_mut().push(location.uri())
        });
    let window = gtk::Window::builder().child(&pane).build();
    window.present();
    pane.set_expanded(true);
    fn widgets(parent: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut all = vec![parent.clone()];
        let mut child = parent.first_child();
        while let Some(widget) = child {
            all.extend(widgets(&widget));
            child = widget.next_sibling();
        }
        all
    }
    let find_row = |address: &str| {
        widgets(pane.upcast_ref()).into_iter().find_map(|widget| {
            let button = widget.downcast::<gtk::Button>().ok()?;
            (button.widget_name() == "jwm-files-gtk-bookmark-row"
                && button.tooltip_text().as_deref() == Some(address))
            .then_some(button)
        })
    };
    let row = || find_row("/chosen");
    let remote = || find_row("sftp://server/keep%20raw");
    until(
        || row().is_some_and(|row| row.is_mapped()) && remote().is_some_and(|row| row.is_mapped()),
        "local and remote bookmark rows mapped",
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    let remote_row = remote().unwrap();
    assert!(opened.borrow().is_empty());
    super::assert_accessible(&remote_row, "Remote", "sftp://server/keep%20raw");
    let edit = |row: &gtk::Button, rename: bool, expected: &str| {
        let actions = widgets(row.upcast_ref());
        let popover = actions
            .iter()
            .find_map(|widget| widget.downcast_ref::<gtk::Popover>())
            .unwrap();
        popover.popup();
        let name = if rename {
            "jwm-files-bookmark-rename"
        } else {
            "jwm-files-bookmark-remove"
        };
        let action = widgets(popover.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.widget_name() == name).then_some(button)
            })
            .unwrap();
        action.emit_clicked();
        let title = if rename {
            "重命名书签"
        } else {
            "移除书签"
        };
        let find_dialog = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|widget| {
                    let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                    (dialog.title().as_deref() == Some(title)).then_some(dialog)
                })
        };
        until(
            || find_dialog().is_some_and(|dialog| dialog.is_mapped()),
            "bookmark edit dialog",
        );
        let dialog = find_dialog().unwrap();
        let accept = dialog
            .widget_for_response(gtk::ResponseType::Accept)
            .unwrap();
        let cancel = dialog
            .widget_for_response(gtk::ResponseType::Cancel)
            .unwrap();
        assert!(accept.is_sensitive());
        assert!(cancel.is_sensitive());
        if !rename {
            assert_eq!(
                dialog.default_widget().as_ref(),
                Some(&cancel),
                "bookmark removal defaults to cancel"
            );
        }
        if rename {
            let entry = widgets(dialog.upcast_ref())
                .into_iter()
                .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
                .unwrap();
            entry.set_text("Updated 资料");
        }
        dialog.response(gtk::ResponseType::Accept);
        until(
            || fs::read(&file).is_ok_and(|bytes| bytes == expected.as_bytes()),
            "bookmark bytes committed",
        );
        if rename {
            until(
                || {
                    widgets(pane.upcast_ref()).into_iter().any(|widget| {
                        widget
                            .downcast::<gtk::Label>()
                            .is_ok_and(|label| label.text() == "Updated 资料")
                    })
                },
                "watcher refreshed renamed label",
            );
        }
    };
    edit(
        &row().unwrap(),
        true,
        &format!("file:///chosen Updated 资料\n{remote_source}"),
    );
    edit(&row().unwrap(), false, remote_source);
    until(|| row().is_none(), "watcher removed exact local row");
    assert_eq!(remote().unwrap(), remote_row);
    assert!(opened.borrow().is_empty());
    remote_row.emit_clicked();
    assert_eq!(*opened.borrow(), ["sftp://server/keep%20raw"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), remote_source);
    edit(
        &remote_row,
        true,
        "ssh://server/keep%20raw Updated 资料\nsmb://server/keep Unsupported\n",
    );
    assert_eq!(remote().unwrap(), remote_row);
    edit(&remote_row, false, "smb://server/keep Unsupported\n");
    until(|| remote().is_none(), "watcher removed exact remote row");
    assert_eq!(*opened.borrow(), ["sftp://server/keep%20raw"]);
    pane.set_expanded(false);
    window.destroy();
    until(
        || worker_resources(&config).0 == 0,
        "bookmark worker closed",
    );
    fs::remove_dir_all(config).unwrap();
}
