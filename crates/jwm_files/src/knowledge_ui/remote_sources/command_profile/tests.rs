use super::*;
use crate::{remote_location::RemoteLocation, remote_ssh};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires private loopback OpenSSH target and bastion, isolated XDG and native display"]
fn native_command_profile_ui_browses_searches_and_reads_verified_sftp() {
    let root_path = std::env::var("JWM_PROFILE_UI_ROOT").unwrap();
    let command_line = std::env::var("JWM_PROFILE_UI_COMMAND").unwrap();
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    assert_eq!(PathBuf::from(&root_path).parent(), data.parent());
    assert!(command_line.contains("127.0.0.1") && command_line.contains(" -J "));
    let profile = Profile::parse(&command_line, &root_path).unwrap();
    let uri = profile.root_uri();
    let root = RemoteLocation::parse(&uri).unwrap().unwrap();
    let local = data.join("local-only");
    std::fs::create_dir(&local).unwrap();
    let store = Store::from_environment().unwrap();
    let space = store.create_space("SSH command acceptance").unwrap();

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SshCommandAcceptance")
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
    let main = app.active_window().unwrap();
    main.activate_action("win.knowledge", None).unwrap();
    let main_widget = main.upcast_ref::<gtk::Widget>();
    let spaces: gtk::ComboBoxText = named(main_widget, "jwm-knowledge-spaces");
    wait(
        || spaces.active_text().is_some(),
        "knowledge space activated",
    );
    let sources: gtk::Button = named(main_widget, "jwm-knowledge-remote-sources");
    sources.emit_clicked();
    let remote = window("jwm-knowledge-remote-window").unwrap();
    let open: gtk::Button = named(remote.upcast_ref(), "jwm-knowledge-ssh-command");
    open.emit_clicked();
    let form = window("jwm-knowledge-ssh-command-dialog")
        .unwrap()
        .downcast::<gtk::Dialog>()
        .unwrap();
    let command: gtk::Entry = named(form.upcast_ref(), "jwm-knowledge-ssh-command-input");
    command.set_text(&command_line);
    let directory: gtk::Entry = named(form.upcast_ref(), "jwm-knowledge-ssh-directory-input");
    directory.set_text(&root_path);
    let password: gtk::PasswordEntry =
        named(form.upcast_ref(), "jwm-knowledge-ssh-session-password");
    password.set_text("fixture-secret-excluded-from-export");
    form.response(gtk::ResponseType::Accept);
    let fingerprint = std::env::var("JWM_PROFILE_UI_FINGERPRINT").unwrap();
    wait(
        || window("jwm-knowledge-ssh-host-key-dialog").is_some(),
        "first SSH connection asks for the unknown host key",
    );
    let trust = window("jwm-knowledge-ssh-host-key-dialog")
        .unwrap()
        .downcast::<gtk::Dialog>()
        .unwrap();
    assert!(
        text_labels(trust.upcast_ref())
            .iter()
            .any(|text| text.contains(&fingerprint))
    );
    trust.response(gtk::ResponseType::Accept);
    let list: gtk::ListBox = named(remote.upcast_ref(), "jwm-knowledge-remote-files");
    let mut report = None;
    let deadline = Instant::now() + Duration::from_secs(25);
    while report.is_none() && Instant::now() < deadline {
        iterate();
        report = (0..)
            .map_while(|index| list.row_at_index(index))
            .find(|row| {
                text_labels(row.upcast_ref())
                    .iter()
                    .any(|name| name == "report.md")
            });
        std::thread::sleep(Duration::from_millis(10));
    }
    let status: gtk::Label = named(remote.upcast_ref(), "jwm-knowledge-remote-status");
    let report = report.unwrap_or_else(|| {
        panic!(
            "command profile did not enumerate the report: {}",
            status.text()
        )
    });
    assert_eq!(
        store.ssh_profiles(space).unwrap(),
        vec![(uri.clone(), profile)]
    );
    list.select_row(Some(&report));
    wait(
        || visible_text(remote.upcast_ref(), "command profile acceptance text"),
        "remote text actually opened",
    );
    let is_recent = || {
        store
            .recent_sources(space)
            .is_ok_and(|recent| !recent.is_empty())
    };
    wait(
        is_recent,
        "command profile preview recorded verified recently opened item",
    );

    let videos = root.child(std::ffi::OsStr::new("media.wav")).unwrap();
    let outside = root
        .parent()
        .unwrap()
        .child(std::ffi::OsStr::new("outside.txt"))
        .unwrap();
    let context = glib::MainContext::default();
    context.block_on(async {
        let outside_result =
            remote_ssh::read_document(&outside.uri(), 1024, &gio::Cancellable::new()).await;
        assert!(outside_result.is_err());
        gio::spawn_blocking(move || {
            let cancel = gio::Cancellable::new();
            let reader = remote_ssh::MediaReader::open(&videos.uri(), &cancel).unwrap();
            assert!(reader.len().unwrap() > 512);
            let mut header = [0u8; 4];
            assert_eq!(reader.read_at(0, &mut header).unwrap(), 4);
            assert_eq!(&header, b"RIFF");
            let mut middle = [0u8; 17];
            assert_eq!(reader.read_at(256, &mut middle).unwrap(), 17);
            reader.verify().unwrap();
        })
        .await
        .unwrap();
    });

    remote.close();
    let locations: gtk::ComboBoxText = named(main_widget, "jwm-knowledge-locations");
    wait(
        || {
            let _ = locations.set_active_id(Some("all"));
            locations.active_id().as_deref() == Some("all")
        },
        "saved command scope appears in the main workspace",
    );
    let query: gtk::Entry = named(main_widget, "jwm-knowledge-unified-query");
    query.set_text("command profile acceptance text");
    let mode: gtk::ComboBoxText = named(main_widget, "jwm-knowledge-unified-mode");
    assert!(mode.set_active_id(Some("content")));
    let combined: gtk::ListBox = named(main_widget, "jwm-knowledge-unified-list");
    wait(
        || combined.row_at_index(0).is_some(),
        "federated body search uses the saved command transport",
    );
    let combined_title = text_labels(combined.row_at_index(0).unwrap().upcast_ref());
    assert!(combined_title.iter().any(|name| name == "report.md"));
    assert!(combined.row_at_index(1).is_none());
    let backup = data.join("exported");
    let store = Store::from_environment().unwrap();
    store
        .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
        .unwrap();
    let records = std::fs::read_to_string(backup.join("records.jsonl")).unwrap();
    assert!(records.contains("remote_ssh_profile"));
    assert!(!records.contains("fixture-secret-excluded-from-export"));
    store.remove_remote_source(space, &uri).unwrap();
    assert!(store.ssh_profile(&root_alias(&root)).unwrap().is_none());
    main.close();
}

fn root_alias(root: &RemoteLocation) -> String {
    crate::profile_route::alias(root).unwrap().to_owned()
}

fn window(name: &str) -> Option<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .and_downcast::<gtk::Window>()
}

fn widgets(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut pending = vec![root.clone()];
    let mut found = Vec::new();
    while let Some(widget) = pending.pop() {
        let mut child = widget.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            pending.push(next);
        }
        found.push(widget);
    }
    found
}

fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    widgets(root)
        .into_iter()
        .find_map(|widget| {
            (widget.widget_name() == name)
                .then(|| widget.downcast().ok())
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn text_labels(root: &gtk::Widget) -> Vec<String> {
    widgets(root)
        .into_iter()
        .filter_map(|widget| {
            widget
                .downcast::<gtk::Label>()
                .ok()
                .map(|label| label.text().into())
        })
        .collect()
}

fn visible_text(root: &gtk::Widget, needle: &str) -> bool {
    widgets(root).into_iter().any(|widget| {
        widget.is_mapped()
            && widget.downcast::<gtk::TextView>().is_ok_and(|view| {
                let buffer = view.buffer();
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains(needle)
            })
    })
}

fn iterate() {
    let context = glib::MainContext::default();
    while context.pending() {
        context.iteration(false);
    }
}

fn wait(check: impl Fn() -> bool, note: &str) {
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        iterate();
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{note}");
}
