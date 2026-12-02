use crate::{copy_ui, row_model, selection::PrimarySelectionExt};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut result = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        result.extend(descendants(&widget));
    }
    result
}

fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "transfer queue timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-transfer-queue-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn named_labels(window: &gtk::Window, name: &str) -> Vec<gtk::Label> {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .filter(|label| label.widget_name() == name)
        .collect()
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_ordinary_copy_persists_history_and_reviews_the_exact_target() {
    use jwm_file_ops::{OperationId, OperationState, OperationStore};
    use std::{ffi::OsStr, os::unix::fs::DirBuilderExt};

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("private-home");
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let origin = fixture.0.join("source");
    let target = fixture.0.join("target");
    let detour = fixture.0.join("detour");
    fs::create_dir(&origin).unwrap();
    fs::create_dir(&target).unwrap();
    fs::create_dir(&detour).unwrap();
    let name = OsStr::from_bytes(b"copy-%\x80.txt");
    fs::write(origin.join(name), b"original content").unwrap();
    let state_home = home.join("test-profile/state");
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_home.clone())),
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.OrdinaryCopyHistoryAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &detour.join("../source"), &home, &[], &buffer);
    let window = app.active_window().unwrap();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let history = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|popup| {
                popup.is_visible()
                    && popup.title().as_deref() == Some(crate::operation_history::TITLE)
            })
            .unwrap()
    };
    action("win.operation-history");
    history().close();
    action("win.operation-history");
    let popup = history();
    until(
        || {
            named_labels(&popup, "jwm-files-operation-history-status")[0].text()
                == "没有文件操作记录。"
        },
        "empty operation history opened",
    );
    assert!(!state_home.exists());
    popup.close();

    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|view| {
            view.is_mapped()
                && view
                    .model()
                    .is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    until(
        || model.native_name_at(0).as_deref() == Some(name),
        "exact source listed",
    );
    assert!(list.grab_focus());
    assert!(selection.select_item(0, true));
    action("win.copy-file");
    action("win.location");
    let address = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .find(gtk::prelude::WidgetExt::is_mapped)
        .unwrap();
    address.set_text(&crate::native_path::path_text(&target).0);
    address.emit_activate();
    until(
        || window.title().as_deref() == Some(crate::browser_title(target.as_os_str()).as_str()),
        "exact destination committed",
    );
    let status = &named_labels(window.upcast_ref(), "jwm-files-operation-status")[0];
    let directory_status = &named_labels(window.upcast_ref(), "jwm-files-directory-status")[0];
    let copied = format!(
        "已复制：{} → {}",
        crate::trash_ui::display_path(detour.join("../source").join(name).as_os_str()),
        crate::trash_ui::display_path(target.as_os_str())
    );
    action("win.paste-file");
    until(
        || {
            // The completion notice precedes a directory refresh that blocks Paste.
            status.text().as_str() == copied
                && model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(name)
                && directory_status.text() == "1 项"
        },
        "ordinary paste completed and its exact destination snapshot committed",
    );
    assert_eq!(fs::read(target.join(name)).unwrap(), b"original content");
    action("win.paste-file");
    until(
        || status.text().contains("目标已有同名项目"),
        "duplicate paste conflict reported",
    );
    assert_eq!(fs::read(target.join(name)).unwrap(), b"original content");

    let root =
        jwm_file_core::open_files_operation_state_root(Some(&home), Some(&state_home), false)
            .unwrap();
    let reader = OperationStore::open_existing(&root).unwrap().unwrap();
    let records = reader.list(OperationId(0), 10).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].state, OperationState::Completed);
    assert_eq!(records[0].intent.sources[0].path, origin.join(name));
    let staging = &records[0].copy_staging.as_ref().unwrap().stage;
    assert_eq!(staging.synced_bytes, b"original content".len() as u64);
    assert!(!target.join(&staging.staging_name).exists());
    assert_eq!(records[1].state, OperationState::Failed);
    assert!(
        reader
            .read_copy_evidence(records[0].id)
            .unwrap()
            .unwrap()
            .observation
            .is_some()
    );
    drop(reader);

    action("win.operation-history");
    let popup = history();
    until(
        || !named_labels(&popup, "jwm-files-operation-history-review-status").is_empty(),
        "saved operations rendered in GTK",
    );
    let button = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.widget_name() == "jwm-files-operation-history-review")
        .unwrap();
    let feedback = &named_labels(&popup, "jwm-files-operation-history-review-status")[0];
    button.emit_clicked();
    until(
        || feedback.text().contains("属性与发布记录一致"),
        "completed target review verified metadata",
    );
    fs::write(target.join(name), b"modified after copy").unwrap();
    button.emit_clicked();
    until(
        || feedback.text().contains("属性已有变化"),
        "changed metadata distinguished from the original observation",
    );
    assert_eq!(fs::read(target.join(name)).unwrap(), b"modified after copy");
    popup.close();
    window.close();
}

#[test]
#[ignore = "requires a private X11 or Wayland display and /dev/shm on another device; run in its own process"]
fn native_cut_paste_journals_local_and_external_cross_volume_items() {
    use jwm_file_ops::{EffectState, OperationId, OperationKind, OperationState, OperationStore};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    gtk::init().unwrap();
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
    let home = fixture.0.join("home");
    let source = fixture.0.join("source");
    let external_source = fixture.0.join("external-source");
    let target = fixture.0.join("target");
    for path in [&home, &source, &external_source, &target] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let cross_target = Path::new("/dev/shm").join(fixture.0.file_name().unwrap());
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&cross_target)
        .unwrap();
    let cross_fixture = Fixture(cross_target.clone());
    assert_ne!(
        fs::metadata(&source).unwrap().dev(),
        fs::metadata(&cross_target).unwrap().dev()
    );
    let file_name = std::ffi::OsStr::from_bytes(b"b-file-%\x80");
    let names = [
        std::ffi::OsStr::new("a-folder"),
        file_name,
        std::ffi::OsStr::new("c-link"),
    ];
    for root in [&source, &external_source] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(names[0]))
            .unwrap();
        fs::write(root.join(names[0]).join("leaf"), b"folder payload").unwrap();
        fs::write(root.join(file_name), b"regular payload").unwrap();
        symlink("../unrelated", root.join(names[2])).unwrap();
    }
    fs::write(fixture.0.join("unrelated"), b"unchanged link target").unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, None),
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.JournaledMoveAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &home, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, selection, rows) = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let rows = selection
                .model()
                .and_downcast::<row_model::FileRowModel>()?;
            Some((list, selection, rows))
        })
        .unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let navigate = |path: &Path| {
        action("win.location");
        address.set_text(&crate::native_path::path_text(path).0);
        address.emit_activate();
        until(
            || window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str()),
            "move destination committed",
        );
    };
    until(|| rows.n_items() == 3, "three local move sources ready");
    assert!(list.grab_focus());
    selection.select_all();
    action("win.cut-file");
    navigate(&target);
    let status = &named_labels(window.upcast_ref(), "jwm-files-operation-status")[0];
    action("win.paste-file");
    until(
        || status.text().contains("已移动 3"),
        "local batch move completed",
    );
    assert!(buffer.borrow().is_none());

    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    crate::system_transfer::publish(
        &clipboard,
        &names
            .iter()
            .map(|name| external_source.join(name))
            .collect::<Vec<_>>(),
        true,
    )
    .unwrap();
    navigate(&cross_target);
    action("win.paste-file");
    until(
        || status.text().contains("已移动 3"),
        "external cross-volume batch move completed",
    );
    for (origin, destination) in [(&source, &target), (&external_source, &cross_target)] {
        for name in names {
            assert!(fs::symlink_metadata(origin.join(name)).is_err());
        }
        assert_eq!(
            fs::read(destination.join(file_name)).unwrap(),
            b"regular payload"
        );
        assert_eq!(
            fs::read(destination.join("a-folder/leaf")).unwrap(),
            b"folder payload"
        );
        assert_eq!(
            fs::read_link(destination.join("c-link")).unwrap(),
            Path::new("../unrelated")
        );
    }
    assert_eq!(
        fs::read(fixture.0.join("unrelated")).unwrap(),
        b"unchanged link target"
    );
    fs::write(source.join("single-file"), b"single move payload").unwrap();
    navigate(&source);
    until(|| rows.n_items() == 1, "single cut source committed");
    assert!(list.grab_focus());
    selection.select_item(0, true);
    action("win.cut-file");
    navigate(&target);
    action("win.paste-file");
    until(
        || status.text().starts_with("已移动："),
        "ordinary single cut completed",
    );
    assert!(!source.join("single-file").exists());
    assert_eq!(
        fs::read(target.join("single-file")).unwrap(),
        b"single move payload"
    );
    let root = jwm_file_core::open_files_state_root(Some(&home), None, false).unwrap();
    let reader = OperationStore::open_existing(&root).unwrap().unwrap();
    let records = reader.list(OperationId(0), 20).unwrap();
    assert_eq!(records.len(), 7);
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.intent.kind, OperationKind::Move);
        assert_eq!(record.state, OperationState::Completed);
        assert_eq!(record.effect, EffectState::Confirmed);
        let expected_source = if index < 3 || index == 6 {
            &source
        } else {
            &external_source
        };
        let expected_target = if index < 3 || index == 6 {
            &target
        } else {
            &cross_target
        };
        assert!(record.intent.sources[0].path.starts_with(expected_source));
        let recorded_name = record
            .intent
            .destination
            .as_ref()
            .unwrap()
            .name
            .as_ref()
            .unwrap();
        assert_eq!(
            record.intent.sources[0].path,
            expected_source.join(recorded_name)
        );
        if index < 6 {
            assert!(names.contains(&recorded_name.as_os_str()));
        } else {
            assert_eq!(recorded_name, "single-file");
        }
        assert_eq!(
            &record.intent.destination.as_ref().unwrap().directory.path,
            expected_target
        );
        if index < 3 || index == 6 {
            assert!(record.move_regular.is_none());
            assert!(record.move_symlink.is_none());
            assert!(record.move_tree.is_none());
            let evidence = record
                .reversal_evidence
                .as_ref()
                .expect("actual same-mount move saves its held-inode reversal witness");
            let parent = fs::symlink_metadata(expected_source).unwrap();
            assert_eq!(
                evidence.original_parent,
                jwm_file_core::FileIdentity {
                    device: parent.dev(),
                    inode: parent.ino()
                }
            );
            let output = record.namespace_output.as_ref().unwrap();
            assert_eq!(&output.name, recorded_name);
            let metadata = fs::symlink_metadata(expected_target.join(&output.name)).unwrap();
            assert_eq!(
                evidence.output,
                jwm_file_core::NamespaceObservation {
                    metadata: jwm_file_core::CopyObservation {
                        file: jwm_file_core::FileIdentity {
                            device: metadata.dev(),
                            inode: metadata.ino()
                        },
                        size: metadata.len(),
                        mtime_seconds: metadata.mtime(),
                        mtime_nanos: metadata.mtime_nsec() as u32,
                        ctime_seconds: metadata.ctime(),
                        ctime_nanos: metadata.ctime_nsec() as u32,
                    },
                    mode: metadata.mode(),
                    uid: metadata.uid(),
                    gid: metadata.gid(),
                    links: metadata.nlink(),
                }
            );
            assert_eq!(
                evidence.output.metadata.file,
                record.intent.sources[0].identity
            );
        } else {
            assert!(
                record.reversal_evidence.is_none(),
                "cross-volume copy and retirement cannot be reversed as an inode-preserving rename"
            );
            let metadata = fs::symlink_metadata(expected_target.join(recorded_name)).unwrap();
            if metadata.is_file() {
                let transfer = record
                    .move_regular
                    .expect("ordinary cross-mount cut uses typed recovery");
                let witness = transfer
                    .destination
                    .expect("destination sync precedes retirement");
                assert!(transfer.source_retired);
                assert_eq!(
                    record.copy_staging.as_ref().unwrap().stage.synced_bytes,
                    metadata.len()
                );
                assert_eq!(
                    witness.metadata.file,
                    record.namespace_output.as_ref().unwrap().identity
                );
                assert_eq!(
                    (witness.metadata.file.device, witness.metadata.file.inode),
                    (metadata.dev(), metadata.ino())
                );
                assert!(
                    record
                        .mutation_progress
                        .move_hold_binding
                        .unwrap()
                        .deletion_started
                );
            } else if metadata.is_dir() {
                let move_proof = record
                    .move_tree
                    .expect("ordinary cross-mount folder cut uses tree recovery");
                let tree = record.tree_copy.as_ref().unwrap();
                let output = record.namespace_output.as_ref().unwrap();
                assert!(tree.synced && move_proof.source_retired);
                assert_eq!(tree.stage.completed, tree.stage.entries);
                assert_eq!(output.identity, tree.stage.tree_identity);
                assert_eq!(
                    (output.identity.device, output.identity.inode),
                    (metadata.dev(), metadata.ino())
                );
                assert!(
                    record
                        .mutation_progress
                        .move_hold_binding
                        .unwrap()
                        .deletion_started
                );
            } else {
                assert!(record.move_regular.is_none());
                assert!(record.move_tree.is_none());
                assert!(metadata.is_symlink());
                let transfer = record
                    .move_symlink
                    .as_ref()
                    .expect("ordinary cross-mount link cut uses typed recovery");
                let witness = transfer.destination.expect("link destination synced");
                assert!(transfer.source_retired && transfer.retirement.is_some());
                assert_eq!(
                    transfer.stage.evidence.target,
                    fs::read_link(expected_target.join(recorded_name))
                        .unwrap()
                        .into_os_string()
                );
                assert_eq!(
                    witness.metadata.file,
                    record.namespace_output.as_ref().unwrap().identity
                );
                assert_eq!(
                    (witness.metadata.file.device, witness.metadata.file.inode),
                    (metadata.dev(), metadata.ino())
                );
            }
        }

        assert!(
            reader
                .history(record.id)
                .unwrap()
                .iter()
                .any(|entry| entry.state == OperationState::Committing)
        );
    }
    let sticky_target = cross_target.join("sticky-target");
    fs::create_dir(&sticky_target).unwrap();
    fs::set_permissions(&sticky_target, fs::Permissions::from_mode(0o1777)).unwrap();
    let sticky_source = external_source.join("sticky-folder");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&sticky_source)
        .unwrap();
    fs::write(sticky_source.join("leaf"), b"sticky target payload").unwrap();
    crate::system_transfer::publish(&clipboard, std::slice::from_ref(&sticky_source), true)
        .unwrap();
    navigate(&sticky_target);
    action("win.paste-file");
    let sticky_output = sticky_target.join("sticky-folder");
    until(
        || sticky_output.join("leaf").is_file() && !sticky_source.exists(),
        "ordinary folder cut completed on the sticky shared target",
    );
    assert_eq!(
        fs::read(sticky_output.join("leaf")).unwrap(),
        b"sticky target payload"
    );
    until(
        || {
            reader
                .list(OperationId(0), 20)
                .unwrap()
                .iter()
                .any(|record| {
                    record
                        .intent
                        .sources
                        .first()
                        .is_some_and(|source| source.path == sticky_source)
                        && record.state == OperationState::Completed
                        && record
                            .move_tree
                            .as_ref()
                            .is_some_and(|proof| proof.source_retired)
                })
        },
        "ordinary folder cut on the shared target saves a durable retirement record",
    );
    window.close();
    drop(cross_fixture);
}

#[test]
#[ignore = "requires a private display and disposable existing XDG_STATE_HOME; run in its own process"]
fn native_copy_kinds_and_duplicates_keep_typed_outputs_and_the_managed_journal() {
    use jwm_file_core::{CopyJournalSlotState, CopyJournalState};
    use jwm_file_ops::{EffectState, OperationId, OperationKind, OperationState, OperationStore};
    use std::{
        ffi::OsStr,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    };

    gtk::init().unwrap();
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
    let home = fixture.0.join("home");
    let source = fixture.0.join("source");
    let target = fixture.0.join("target");
    let managed_target = fixture.0.join("managed-target");
    for path in [&home, &source, &target, &managed_target] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let state_path = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .expect("a disposable existing XDG_STATE_HOME is required");
    assert!(state_path.is_absolute());
    let state_root =
        jwm_file_core::open_files_state_root(Some(&home), Some(&state_path), false).unwrap();
    assert!(
        OperationStore::open_existing(&state_root)
            .unwrap()
            .is_none(),
        "use a fresh disposable operation-state profile"
    );
    let regular = OsStr::from_bytes(b"b-file-%\x80.txt");
    let names = [OsStr::new("a-folder"), regular, OsStr::new("c-link")];
    fs::DirBuilder::new()
        .mode(0o700)
        .create(source.join(names[0]))
        .unwrap();
    fs::write(source.join("a-folder/leaf"), b"tree payload").unwrap();
    fs::write(source.join(regular), b"regular payload").unwrap();
    symlink("../unrelated", source.join(names[2])).unwrap();
    fs::write(fixture.0.join("unrelated"), b"unchanged link target").unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_path)),
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.AllCopyJournalAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &home, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, selection, rows) = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let rows = selection
                .model()
                .and_downcast::<row_model::FileRowModel>()?;
            Some((list, selection, rows))
        })
        .unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let navigate = |path: &Path| {
        action("win.location");
        address.set_text(&crate::native_path::path_text(path).0);
        address.emit_activate();
        until(
            || window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str()),
            "copy destination committed",
        );
    };
    let select = |chosen: &[&OsStr]| {
        until(
            || {
                chosen.iter().all(|name| {
                    (0..rows.n_items())
                        .any(|index| rows.native_name_at(index).as_deref() == Some(*name))
                })
            },
            "requested native copy rows ready",
        );
        assert!(list.grab_focus());
        selection.unselect_all();
        for name in chosen {
            let index = (0..rows.n_items())
                .find(|index| rows.native_name_at(*index).as_deref() == Some(*name))
                .unwrap();
            assert!(selection.select_item(index, false));
        }
    };
    select(&names);
    action("win.copy-file");
    navigate(&target);
    let status = &named_labels(window.upcast_ref(), "jwm-files-operation-status")[0];
    action("win.paste-file");
    until(
        || status.text().contains("已复制 3"),
        "three copy kinds completed",
    );
    let occupied = [
        OsStr::new("a-folder (copy)"),
        OsStr::from_bytes(b"b-file-%\x80 (copy).txt"),
        OsStr::new("c-link (copy)"),
    ];
    for name in occupied {
        fs::write(target.join(name), b"existing sibling sentinel").unwrap();
    }
    select(&names);
    action("win.duplicate-file");
    until(
        || status.text().contains("已创建副本 3"),
        "mixed duplicates completed",
    );
    let duplicates = [
        OsStr::new("a-folder (copy 2)"),
        OsStr::from_bytes(b"b-file-%\x80 (copy 2).txt"),
        OsStr::new("c-link (copy 2)"),
    ];
    assert_eq!(
        fs::read(target.join(duplicates[0]).join("leaf")).unwrap(),
        b"tree payload"
    );
    assert_eq!(
        fs::read(target.join(duplicates[1])).unwrap(),
        b"regular payload"
    );
    assert_eq!(
        fs::read_link(target.join(duplicates[2])).unwrap(),
        Path::new("../unrelated")
    );
    for name in occupied {
        assert_eq!(
            fs::read(target.join(name)).unwrap(),
            b"existing sibling sentinel"
        );
    }

    navigate(&source);
    select(&[regular]);
    action("win.copy-file");
    navigate(&managed_target);
    action("win.paste-with-record");
    let directory_status = &named_labels(window.upcast_ref(), "jwm-files-directory-status")[0];
    until(
        || {
            // Paste-as-copy also requires the post-copy directory refresh to finish.
            status.text() == "已复制并保存记录 01。"
                && rows.n_items() == 1
                && rows.native_name_at(0).as_deref() == Some(regular)
                && directory_status.text() == "1 项"
        },
        "managed copy recorded and its exact destination snapshot committed",
    );
    assert_eq!(
        fs::read(managed_target.join(regular)).unwrap(),
        b"regular payload"
    );
    action("win.paste-as-copy");
    until(
        || status.text().contains("已复制为副本"),
        "keep-both regular paste completed",
    );
    let keep_both = OsStr::from_bytes(b"b-file-%\x80 (copy).txt");
    assert_eq!(
        fs::read(managed_target.join(keep_both)).unwrap(),
        b"regular payload"
    );
    navigate(&target);
    select(&[names[0]]);
    action("win.duplicate-file");
    until(
        || target.join("a-folder (copy 3)/leaf").exists() && status.text().contains("已复制为副本"),
        "single tree duplicate completed",
    );
    until(
        || {
            (0..rows.n_items()).any(|index| {
                rows.native_name_at(index).as_deref() == Some(names[0])
                    && selection.is_selected(index)
            })
        },
        "single duplicate preserves the original selection",
    );
    assert_eq!(
        fs::read(fixture.0.join("unrelated")).unwrap(),
        b"unchanged link target"
    );

    let reader = OperationStore::open_existing(&state_root).unwrap().unwrap();
    let records = reader.list(OperationId(0), 20).unwrap();
    assert_eq!(records.len(), 9);
    assert_eq!(
        records
            .iter()
            .filter(|record| record.intent.kind == OperationKind::Duplicate)
            .count(),
        5
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.intent.kind == OperationKind::CopyTree)
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.intent.kind == OperationKind::CopySymlink)
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.intent.kind == OperationKind::CopyWithRecord)
            .count(),
        1
    );
    for record in records {
        assert_eq!(record.state, OperationState::Completed);
        assert_eq!(record.effect, EffectState::Confirmed);
        if matches!(
            record.intent.kind,
            OperationKind::Duplicate
                | OperationKind::CopyTree
                | OperationKind::CopySymlink
                | OperationKind::CopyWithRecord
        ) {
            let output = record
                .namespace_output
                .as_ref()
                .expect("verified generic copy output");
            assert_eq!(
                record.mutation_progress.publication_candidate.as_ref(),
                Some(output)
            );
            assert!(record.mutation_progress.publication_attempts >= 1);
            let path = record
                .intent
                .destination
                .as_ref()
                .unwrap()
                .directory
                .path
                .join(&output.name);
            let metadata = fs::symlink_metadata(&path).unwrap();
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                (output.identity.device, output.identity.inode)
            );
            assert!(
                record
                    .detail
                    .contains(&crate::trash_ui::display_path(path.as_os_str()))
            );
            if record.intent.kind == OperationKind::Duplicate {
                assert!(record.intent.destination.as_ref().unwrap().name.is_none());
            }
        }
        if record.intent.kind == OperationKind::Copy {
            assert!(
                reader
                    .read_copy_evidence(record.id)
                    .unwrap()
                    .unwrap()
                    .observation
                    .is_some()
            );
        }
    }
    let legacy = jwm_file_core::inspect_managed_copy_journal(&state_root).unwrap();
    assert_eq!(legacy.occupied().len(), 1);
    let CopyJournalSlotState::Readable(record) = &legacy.occupied()[0].state else {
        panic!("legacy managed record must remain readable")
    };
    assert!(matches!(record.state, CopyJournalState::Published(_)));
    assert_eq!(record.destination_parent, managed_target);
    assert_eq!(record.name, regular);
    window.close();
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn queued_transfers_keep_sources_destinations_and_fifo_order() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let first = fixture.0.join("first-target");
    let second = fixture.0.join("second-target");
    let moved = fixture.0.join("move-target");
    let removed = fixture.0.join("removed-target");
    let conflicting = fixture.0.join("conflict-target");
    let replaced = fixture.0.join("replacement-target");
    let external_source = fixture.0.join("external-source");
    let external_target = fixture.0.join("external-target");
    let elsewhere = fixture.0.join("elsewhere");
    for path in [
        &source,
        &first,
        &second,
        &moved,
        &removed,
        &conflicting,
        &replaced,
        &external_source,
        &external_target,
        &elsewhere,
    ] {
        fs::create_dir(path).unwrap();
    }
    fs::create_dir(source.join("a-blocked-tree")).unwrap();
    fs::write(
        source.join("a-blocked-tree/payload"),
        b"first tree contents",
    )
    .unwrap();
    let copied_name = std::ffi::OsStr::from_bytes(b"copy raw%\x80.txt");
    fs::write(source.join(copied_name), b"copy source exact contents").unwrap();
    fs::write(source.join("cut.txt"), b"move source exact contents").unwrap();
    fs::write(source.join("remove.txt"), b"must stay in source").unwrap();
    fs::write(source.join("replace.txt"), b"original queued cut").unwrap();
    fs::write(conflicting.join(copied_name), b"keep existing conflict").unwrap();
    let moved_identity = fs::metadata(source.join("cut.txt")).unwrap();
    let external_name = std::ffi::OsStr::from_bytes(b"external raw%\x81.txt");
    let external = external_source.join(external_name);
    fs::write(&external, b"observed external cut").unwrap();
    let external_identity = fs::metadata(&external).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TransferQueueAcceptance")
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
    let primary = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let rows = selection
                .model()
                .and_downcast::<row_model::FileRowModel>()?;
            Some((list, selection, rows))
        })
        .unwrap();
    let (list, selection, rows) = primary;
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let controllers = window.observe_controllers();
    let shortcuts = (0..controllers.n_items())
        .filter_map(|index| {
            controllers
                .item(index)
                .and_downcast::<gtk::EventControllerKey>()
        })
        .find(|controller| {
            controller
                .property::<Option<glib::GString>>("name")
                .as_deref()
                == Some("jwm-files-file-shortcuts")
        })
        .unwrap();
    let shortcut = |key: gtk::gdk::Key| {
        use glib::translate::IntoGlib;
        assert!(list.grab_focus());
        assert!(shortcuts.emit_by_name::<bool>(
            "key-pressed",
            &[
                &key.into_glib(),
                &0u32,
                &gtk::gdk::ModifierType::CONTROL_MASK
            ],
        ));
    };
    let at = |path: &Path, count: u32| {
        let title = crate::browser_title(path.as_os_str());
        until(
            || window.title().as_deref() == Some(title.as_str()) && rows.n_items() == count,
            "exact native directory and complete model",
        );
    };
    let navigate = |path: &Path| {
        gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
        address.set_text(path.to_str().unwrap());
        address.emit_activate();
        at(path, fs::read_dir(path).unwrap().count() as u32);
    };
    let select = |name: &std::ffi::OsStr| {
        let index = (0..rows.n_items())
            .find(|&index| rows.native_name_at(index).as_deref() == Some(name))
            .unwrap();
        selection.set_selected(index);
    };
    let enqueue = |name: &std::ffi::OsStr, cut: bool, destination: &Path| {
        navigate(&source);
        select(name);
        shortcut(if cut {
            gtk::gdk::Key::x
        } else {
            gtk::gdk::Key::c
        });
        navigate(destination);
        shortcut(gtk::gdk::Key::v);
    };
    let queued_details = || {
        named_labels(&window, "jwm-files-transfer-queued-detail")
            .into_iter()
            .map(|label| label.text().to_string())
            .collect::<Vec<_>>()
    };
    at(&source, 5);
    let gate = copy_ui::TREE_COPY_TEST_GATE.lock().unwrap();
    select(std::ffi::OsStr::new("a-blocked-tree"));
    shortcut(gtk::gdk::Key::c);
    navigate(&first);
    shortcut(gtk::gdk::Key::v);
    until(
        || {
            descendants(window.upcast_ref()).into_iter().any(|widget| {
                widget.downcast::<gtk::ProgressBar>().is_ok_and(|bar| {
                    bar.widget_name() == "jwm-files-transfer-progress" && bar.is_mapped()
                })
            })
        },
        "first transfer is active while blocked",
    );

    let queue_menu = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let button = widget.downcast::<gtk::MenuButton>().ok()?;
            (button.widget_name() == "jwm-files-transfer-queue").then_some(button)
        })
        .unwrap();
    // Wayland popups are mapped asynchronously. Wait for each open and
    // close rather than inspecting labels that remain in a hidden popover.
    let open_queue = || {
        queue_menu.popup();
        until(
            || queue_menu.popover().is_some_and(|popup| popup.is_mapped()),
            "queue popup mapped",
        );
    };
    let close_queue = || {
        queue_menu.popdown();
        until(
            || queue_menu.popover().is_none_or(|popup| !popup.is_mapped()),
            "queue popup unmapped",
        );
    };
    for (index, (name, cut, destination)) in [
        (copied_name, false, second.as_path()),
        (std::ffi::OsStr::new("cut.txt"), true, moved.as_path()),
        (std::ffi::OsStr::new("remove.txt"), false, removed.as_path()),
        (copied_name, false, conflicting.as_path()),
        (
            std::ffi::OsStr::new("replace.txt"),
            true,
            replaced.as_path(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        enqueue(name, cut, destination);
        let count = format!("等待中的传输（{}）", index + 1);
        until(
            || queue_menu.label().as_deref() == Some(count.as_str()),
            "queued task count",
        );
        open_queue();
        until(
            || queued_details().len() == index + 1,
            "the next immutable job entered the queue",
        );
        close_queue();
    }
    open_queue();
    until(
        || {
            queued_details().len() == 5
                && named_labels(&window, "jwm-files-transfer-queued-detail")
                    .iter()
                    .all(|label| {
                        label
                            .parent()
                            .is_some_and(|row| row.widget_name() == "jwm-files-transfer-ready")
                    })
        },
        "five immutable pending jobs",
    );
    let details = queued_details();
    for (line, target) in details
        .iter()
        .zip([&second, &moved, &removed, &conflicting, &replaced])
    {
        assert!(line.contains(target.to_str().unwrap()), "{line}");
    }
    assert!(!first.join("a-blocked-tree").exists());
    assert!(!second.join(copied_name).exists());
    assert!(!moved.join("cut.txt").exists());
    assert!(source.join("cut.txt").exists());
    let find_remove = || {
        let row = named_labels(&window, "jwm-files-transfer-queued-detail")
            .into_iter()
            .find(|label| label.is_mapped() && label.text().contains(removed.to_str().unwrap()))?
            .parent()?;
        descendants(&row).into_iter().find_map(|widget| {
            let button = widget.downcast::<gtk::Button>().ok()?;
            (button.widget_name() == "jwm-files-transfer-remove" && button.is_mapped())
                .then_some(button)
        })
    };
    until(|| find_remove().is_some(), "queued task remove control");
    find_remove().unwrap().emit_clicked();
    until(
        || queued_details().len() == 4,
        "removed request left the queue",
    );
    assert!(
        !queued_details()
            .iter()
            .any(|line| line.contains(removed.to_str().unwrap()))
    );

    close_queue();
    navigate(&external_target);
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    let external_uris = format!("cut\n{}", gio::File::for_path(&external).uri()).into_bytes();
    clipboard
        .set_content(Some(&gtk::gdk::ContentProvider::for_bytes(
            "x-special/gnome-copied-files",
            &glib::Bytes::from_owned(external_uris),
        )))
        .unwrap();
    shortcut(gtk::gdk::Key::v);
    until(
        || queue_menu.label().as_deref() == Some("等待中的传输（5）"),
        "external cut reserved its place in the queue",
    );
    open_queue();
    until(
        || {
            named_labels(&window, "jwm-files-transfer-queued-detail")
                .iter()
                .any(|label| {
                    label.text().contains(external_target.to_str().unwrap())
                        && label
                            .parent()
                            .is_some_and(|row| row.widget_name() == "jwm-files-transfer-ready")
                })
        },
        "external cut source was pinned before it became ready",
    );
    close_queue();
    fs::remove_file(&external).unwrap();
    fs::write(&external, b"external replacement must stay").unwrap();
    let external_replacement = fs::metadata(&external).unwrap();
    assert_ne!(
        (external_identity.dev(), external_identity.ino()),
        (external_replacement.dev(), external_replacement.ino()),
        "the queued descriptor must retain its unlinked original inode"
    );
    fs::rename(
        source.join("replace.txt"),
        source.join("saved-original.txt"),
    )
    .unwrap();
    fs::write(source.join("replace.txt"), b"replacement must stay").unwrap();
    navigate(&elsewhere);
    gtk::prelude::WidgetExt::display(&window)
        .clipboard()
        .set_text("unrelated later clipboard contents");
    drop(gate);
    until(
        || {
            first.join("a-blocked-tree/payload").is_file()
                && second.join(copied_name).is_file()
                && moved.join("cut.txt").is_file()
                && queue_menu.label().as_deref() == Some("传输记录")
                && !descendants(window.upcast_ref()).into_iter().any(|widget| {
                    widget.downcast::<gtk::ProgressBar>().is_ok_and(|bar| {
                        bar.widget_name() == "jwm-files-transfer-progress" && bar.is_mapped()
                    })
                })
        },
        "FIFO jobs finished against their captured targets",
    );
    assert_eq!(
        fs::read(first.join("a-blocked-tree/payload")).unwrap(),
        b"first tree contents"
    );
    assert_eq!(
        fs::read(second.join(copied_name)).unwrap(),
        b"copy source exact contents"
    );
    assert_eq!(
        fs::read(moved.join("cut.txt")).unwrap(),
        b"move source exact contents"
    );
    let moved_result = fs::metadata(moved.join("cut.txt")).unwrap();
    assert_eq!(
        (moved_result.dev(), moved_result.ino()),
        (moved_identity.dev(), moved_identity.ino()),
    );
    assert!(!source.join("cut.txt").exists());
    assert!(!removed.join("remove.txt").exists());
    assert_eq!(
        fs::read(source.join("remove.txt")).unwrap(),
        b"must stay in source"
    );
    assert_eq!(
        fs::read(conflicting.join(copied_name)).unwrap(),
        b"keep existing conflict"
    );
    assert_eq!(
        fs::read(source.join("saved-original.txt")).unwrap(),
        b"original queued cut"
    );
    assert_eq!(
        fs::read(source.join("replace.txt")).unwrap(),
        b"replacement must stay"
    );
    assert!(!replaced.join("replace.txt").exists());
    assert!(!external_target.join(external_name).exists());
    assert_eq!(
        fs::read(&external).unwrap(),
        b"external replacement must stay"
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    open_queue();
    let history = named_labels(&window, "jwm-files-transfer-recent-result")
        .into_iter()
        .map(|label| label.text().to_string())
        .collect::<Vec<_>>();
    assert!(
        history
            .iter()
            .any(|line| line.contains(second.to_str().unwrap()))
    );
    assert!(
        history
            .iter()
            .any(|line| line.contains(moved.to_str().unwrap()))
    );
    let copied_position = history
        .iter()
        .position(|line| line.contains(second.to_str().unwrap()))
        .unwrap();
    let moved_position = history
        .iter()
        .position(|line| line.contains(moved.to_str().unwrap()))
        .unwrap();
    assert!(
        moved_position < copied_position,
        "recent results retain FIFO execution order"
    );
    window.close();
    println!(
        "GTK4 transfer queue: FIFO capture, navigation, clipboard changes, queued removal, conflicts and replaced cuts verified"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run this native test in its own process"]
fn queued_batch_history_keeps_exact_reports_after_later_completion() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::{cell::Cell, rc::Rc};
    gtk::init().unwrap();
    let fixture = Fixture::new();
    fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o700)).unwrap();
    let blocked_source = fixture.0.join("blocked-source");
    let blocked_target = fixture.0.join("blocked-target");
    let first_source = fixture.0.join("first-source");
    let first_target = fixture
        .0
        .join(std::ffi::OsStr::from_bytes(b"first-target%\x87"));
    let second_source = fixture.0.join("second-source");
    let second_target = fixture.0.join("second-target");
    let local_source = fixture.0.join("local-cut-source");
    let local_target = fixture.0.join("local-cut-target");
    let cancel_source = fixture.0.join("cancel-source");
    let cancel_target = fixture.0.join("cancel-target");
    let later_target = fixture.0.join("later-target");
    let elsewhere = fixture.0.join("elsewhere");
    for path in [
        &blocked_source,
        &blocked_target,
        &first_source,
        &first_target,
        &second_source,
        &second_target,
        &local_source,
        &local_target,
        &cancel_source,
        &cancel_target,
        &later_target,
        &elsewhere,
    ] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(blocked_source.join("tree"))
        .unwrap();
    fs::write(blocked_source.join("tree/payload"), b"blocked tree").unwrap();
    let raw_conflict = std::ffi::OsStr::from_bytes(b"raw conflict%\x80.txt");
    fs::write(first_source.join("first-good.txt"), b"first batch good").unwrap();
    fs::write(
        first_source.join(raw_conflict),
        b"first batch conflict source",
    )
    .unwrap();
    fs::write(
        first_target.join(raw_conflict),
        b"untouched target conflict",
    )
    .unwrap();
    let second_raw = std::ffi::OsStr::from_bytes(b"second raw%\x81.txt");
    fs::write(second_source.join("second-good.txt"), b"second batch good").unwrap();
    fs::write(second_source.join(second_raw), b"second raw payload").unwrap();
    let cancelled_folder = std::ffi::OsStr::from_bytes(b"cancel-folder%\x82");
    fs::write(
        cancel_source.join("published.txt"),
        b"published before cancellation",
    )
    .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(cancel_source.join(cancelled_folder))
        .unwrap();
    fs::write(
        cancel_source.join(cancelled_folder).join("payload"),
        b"cancelled tree source",
    )
    .unwrap();
    fs::write(cancel_source.join("not-started.txt"), b"not started source").unwrap();
    fs::write(elsewhere.join("guard"), b"unrelated directory").unwrap();
    let replaced_local_name = std::ffi::OsStr::from_bytes(b"a-local-raw%\x85.txt");
    let replaced_local = local_source.join(replaced_local_name);
    let verified_local = local_source.join("z-local-good.txt");
    fs::write(&replaced_local, b"original local cut inode").unwrap();
    fs::write(&verified_local, b"verified local cut payload").unwrap();
    let old_local_identity = fs::metadata(&replaced_local).unwrap();
    let good_local_identity = fs::metadata(&verified_local).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchHistoryAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &blocked_source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, selection, rows) = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let rows = selection
                .model()
                .and_downcast::<row_model::FileRowModel>()?;
            Some((list, selection, rows))
        })
        .unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && rows.n_items() as usize == fs::read_dir(path).unwrap().count()
            },
            "the exact report fixture directory committed",
        );
    };
    let navigate = |path: &Path| {
        action("win.location");
        address.set_text(&crate::native_path::path_text(path).0);
        address.emit_activate();
        at(path);
    };
    let queue = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let menu = widget.downcast::<gtk::MenuButton>().ok()?;
            (menu.widget_name() == "jwm-files-transfer-queue").then_some(menu)
        })
        .unwrap();
    let report = || {
        app.windows().into_iter().find(|panel| {
            panel.is_mapped() && panel.title().as_deref() == Some(crate::batch_copy_result::TITLE)
        })
    };
    let read_report = |target: &Path| {
        until(
            || report().is_some(),
            "the selected history result panel mapped",
        );
        let panel = report().unwrap();
        let target_label = named_labels(&panel, "jwm-files-batch-target")
            .pop()
            .unwrap();
        assert_eq!(
            target_label.text(),
            format!(
                "目标：{}",
                crate::trash_ui::display_path(target.as_os_str())
            )
        );
        let detail = descendants(panel.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let view = widget.downcast::<gtk::TextView>().ok()?;
                (view.widget_name() == "jwm-files-batch-report").then_some(view)
            })
            .unwrap();
        assert!(!detail.is_editable());
        let text = detail.buffer().text(
            &detail.buffer().start_iter(),
            &detail.buffer().end_iter(),
            true,
        );
        let text = text.to_string();
        panel.close();
        until(|| report().is_none(), "the inspected history panel closed");
        text
    };
    let check_report = |target: &Path, expected: &[&str]| {
        let text = read_report(target);
        assert_eq!(text.lines().count(), expected.len());
        for line in expected {
            assert!(
                text.lines().any(|actual| actual == *line),
                "missing report line {line}: {text}"
            );
        }
    };
    let open_history = |target: &Path| {
        queue.popup();
        let label = named_labels(&window, "jwm-files-transfer-recent-result")
            .into_iter()
            .find(|label| {
                label
                    .text()
                    .contains(&crate::trash_ui::display_path(target.as_os_str()))
            })
            .unwrap();
        let button = descendants(&label.parent().unwrap())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.widget_name() == "jwm-files-transfer-recent-report").then_some(button)
            })
            .unwrap();
        until(
            || button.is_mapped(),
            "the exact batch history detail button mapped",
        );
        button.emit_clicked();
        queue.popdown();
    };
    let history = |target: &Path, expected: &[&str]| {
        open_history(target);
        check_report(target, expected);
    };
    at(&blocked_source);
    let gate = copy_ui::TREE_COPY_TEST_GATE.lock().unwrap();
    selection.select_all();
    action("win.copy-file");
    navigate(&blocked_target);
    action("win.paste-file");
    until(
        || {
            descendants(window.upcast_ref()).into_iter().any(|widget| {
                widget.downcast::<gtk::ProgressBar>().is_ok_and(|bar| {
                    bar.widget_name() == "jwm-files-transfer-progress" && bar.is_mapped()
                })
            })
        },
        "the initial tree job held the real transfer queue",
    );
    navigate(&local_source);
    selection.select_all();
    action("win.cut-file");
    let held_local = fixture.0.join("held-local-original");
    fs::rename(&replaced_local, &held_local).unwrap();
    fs::write(&replaced_local, b"replacement local path must stay").unwrap();
    let local_replacement = fs::metadata(&replaced_local).unwrap();
    assert_ne!(
        (local_replacement.dev(), local_replacement.ino()),
        (old_local_identity.dev(), old_local_identity.ino())
    );
    navigate(&local_target);
    action("win.paste-file");
    queue.popup();
    until(
        || {
            named_labels(&window, "jwm-files-transfer-queued-detail")
                .iter()
                .any(|label| {
                    label.text().contains(local_target.to_str().unwrap())
                        && label.parent().is_some_and(|parent| {
                            parent.widget_name() == "jwm-files-transfer-ready"
                        })
                })
        },
        "the local cut kept a per-item refusal while verified items entered Ready",
    );
    queue.popdown();
    assert!(!local_target.join("z-local-good.txt").exists());
    assert_eq!(
        fs::read(&verified_local).unwrap(),
        b"verified local cut payload"
    );
    for (index, (source, target)) in [
        (&first_source, &first_target),
        (&second_source, &second_target),
    ]
    .into_iter()
    .enumerate()
    {
        navigate(source);
        selection.select_all();
        action("win.copy-file");
        navigate(target);
        action("win.paste-file");
        until(
            || queue.label().as_deref() == Some(format!("等待中的传输（{}）", index + 2).as_str()),
            "a real selected batch entered the blocked queue",
        );
    }
    navigate(&elsewhere);
    drop(gate);
    until(
        || second_target.join(second_raw).exists() && queue.label().as_deref() == Some("传输记录"),
        "both queued batches completed in their captured directories",
    );
    assert_eq!(
        fs::read(first_target.join("first-good.txt")).unwrap(),
        b"first batch good"
    );
    assert_eq!(
        fs::read(first_target.join(raw_conflict)).unwrap(),
        b"untouched target conflict"
    );
    assert_eq!(
        fs::read(first_source.join(raw_conflict)).unwrap(),
        b"first batch conflict source"
    );
    let first_lines = [
        "first-good.txt：已复制",
        r"raw conflict%\x80.txt：目标同名，未覆盖",
    ];
    let second_lines = ["second-good.txt：已复制", r"second raw%\x81.txt：已复制"];
    assert!(!verified_local.exists());
    assert!(!local_target.join(replaced_local_name).exists());
    assert_eq!(
        fs::read(&replaced_local).unwrap(),
        b"replacement local path must stay"
    );
    assert_eq!(fs::read(&held_local).unwrap(), b"original local cut inode");
    assert_eq!(
        fs::metadata(&held_local).unwrap().ino(),
        old_local_identity.ino()
    );
    let good_local_moved = fs::metadata(local_target.join("z-local-good.txt")).unwrap();
    assert_eq!(
        (good_local_moved.dev(), good_local_moved.ino()),
        (good_local_identity.dev(), good_local_identity.ino())
    );
    assert_eq!(
        fs::read(local_target.join("z-local-good.txt")).unwrap(),
        b"verified local cut payload"
    );
    open_history(&local_target);
    let local_body = read_report(&local_target);
    let local_lines = local_body.lines().map(str::to_owned).collect::<Vec<_>>();
    assert_eq!(local_lines.len(), 2);
    assert!(local_lines[0].starts_with(&format!(
        "{}：源项目已变化，无法排入队列：",
        crate::trash_ui::display_path(replaced_local.as_os_str())
    )));
    assert_eq!(local_lines[1], "z-local-good.txt：已移动");
    action("win.batch-copy-result");
    check_report(&second_target, &second_lines);
    history(&first_target, &first_lines);
    let local_expected = local_lines.iter().map(String::as_str).collect::<Vec<_>>();
    history(&local_target, &local_expected);
    history(&second_target, &second_lines);
    action("win.batch-copy-result");
    check_report(&second_target, &second_lines);

    let gate = copy_ui::TREE_COPY_TEST_GATE.lock().unwrap();
    navigate(&cancel_target);
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    let uris = [
        cancel_source.join("published.txt"),
        cancel_source.join(cancelled_folder),
        cancel_source.join("not-started.txt"),
        cancel_source.join(std::ffi::OsStr::from_bytes(
            b"missing-after-cancel%\x86.txt",
        )),
    ]
    .map(|path| gio::File::for_path(path).uri().to_string())
    .join("\r\n")
        + "\r\n";
    clipboard
        .set_content(Some(&gtk::gdk::ContentProvider::for_bytes(
            "text/uri-list",
            &glib::Bytes::from_owned(uris.into_bytes()),
        )))
        .unwrap();
    action("win.paste-file");
    until(
        || {
            cancel_target.join("published.txt").exists()
                && descendants(window.upcast_ref()).into_iter().any(|widget| {
                    widget.downcast::<gtk::ProgressBar>().is_ok_and(|bar| {
                        bar.widget_name() == "jwm-files-transfer-progress"
                            && bar.text().is_some_and(|text| text.starts_with("2/4"))
                    })
                })
        },
        "the second external item reached the deterministic tree gate after publishing the first",
    );
    action("win.cancel-file-copy");
    drop(gate);
    until(
        || {
            named_labels(&window, "jwm-files-operation-status")
                .iter()
                .any(|label| {
                    let text = label.text();
                    text.starts_with("批量复制")
                        && text.contains("已复制 1")
                        && text.contains("已取消 1")
                        && text.contains("未开始 1")
                        && text.contains("失败 1")
                })
        },
        "the actual partial cancellation kept its published result",
    );
    assert!(!cancel_target.join(cancelled_folder).exists());
    assert!(!cancel_target.join("not-started.txt").exists());
    action("win.batch-copy-result");
    let cancelled_body = read_report(&cancel_target);
    let cancelled_lines = cancelled_body
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(cancelled_lines.len(), 4);
    assert_eq!(cancelled_lines[0], "published.txt：已复制");
    assert_eq!(
        cancelled_lines[1],
        r"cancel-folder%\x82：已取消，此项未写入"
    );
    assert_eq!(cancelled_lines[2], "not-started.txt：未开始");
    let missing_after_cancel = cancel_source.join(std::ffi::OsStr::from_bytes(
        b"missing-after-cancel%\x86.txt",
    ));
    assert!(cancelled_lines[3].starts_with(&format!(
        "{}：无法读取源项目：",
        crate::trash_ui::display_path(missing_after_cancel.as_os_str())
    )));

    let multi_a = fixture.0.join("multi-a");
    let multi_b = fixture.0.join("multi-b");
    let multi_missing = fixture.0.join("multi-missing");
    let multi_copy = fixture.0.join("multi-copy-target");
    let multi_move = fixture.0.join("multi-move-target");
    for path in [&multi_a, &multi_b, &multi_missing, &multi_copy, &multi_move] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let basename = std::ffi::OsStr::from_bytes(b"same raw%\x83.txt");
    let source_a = multi_a.join(basename);
    let source_b = multi_b.join(basename);
    let missing = multi_missing.join(std::ffi::OsStr::from_bytes(b"missing%\x84.txt"));
    fs::write(&source_a, b"first same-basename source").unwrap();
    fs::write(&source_b, b"second same-basename source").unwrap();
    let source_a_identity = fs::metadata(&source_a).unwrap();
    let sources = [&source_a, &source_b, &missing];
    let source_uris = sources
        .map(|path| gio::File::for_path(path).uri().to_string())
        .join("\n")
        + "\n";
    let mut multi_reports = Vec::new();
    for (cut, destination, verb) in [(false, &multi_copy, "复制"), (true, &multi_move, "移动")]
    {
        navigate(destination);
        let (mime, content) = if cut {
            (
                "x-special/gnome-copied-files",
                format!("cut\n{source_uris}"),
            )
        } else {
            ("text/uri-list", source_uris.clone())
        };
        clipboard
            .set_content(Some(&gtk::gdk::ContentProvider::for_bytes(
                mime,
                &glib::Bytes::from_owned(content.into_bytes()),
            )))
            .unwrap();
        action("win.paste-file");
        until(
            || {
                named_labels(&window, "jwm-files-operation-status")
                    .iter()
                    .any(|label| {
                        let text = label.text();
                        text.starts_with(&format!("批量{verb}"))
                            && text.contains(&format!("已{verb} 1"))
                            && text.contains("同名跳过 1")
                            && text.contains("失败 1")
                    })
            },
            "a multi-parent batch completed with one publication, one conflict and one refused source",
        );
        action("win.batch-copy-result");
        let body = read_report(destination);
        let lines = body.lines().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            format!(
                "{}：已{verb}",
                crate::trash_ui::display_path(source_a.as_os_str())
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "{}：目标同名，未覆盖",
                crate::trash_ui::display_path(source_b.as_os_str())
            )
        );
        assert!(lines[2].starts_with(&format!(
            "{}：无法读取源项目：",
            crate::trash_ui::display_path(missing.as_os_str())
        )));
        assert_eq!(
            fs::read(destination.join(basename)).unwrap(),
            b"first same-basename source"
        );
        assert_eq!(fs::read_dir(destination).unwrap().count(), 1);
        assert_eq!(fs::read(&source_b).unwrap(), b"second same-basename source");
        if cut {
            assert!(!source_a.exists());
            let moved = fs::metadata(destination.join(basename)).unwrap();
            assert_eq!(
                (moved.dev(), moved.ino()),
                (source_a_identity.dev(), source_a_identity.ino())
            );
        } else {
            assert_eq!(fs::read(&source_a).unwrap(), b"first same-basename source");
        }
        multi_reports.push((destination, lines));
    }
    navigate(&second_source);
    selection.select_all();
    action("win.copy-file");
    navigate(&later_target);
    action("win.paste-file");
    until(
        || later_target.join(second_raw).exists() && queue.label().as_deref() == Some("传输记录"),
        "a later batch replaced the latest report after the cancelled batch",
    );
    let cancelled_expected = cancelled_lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    history(&cancel_target, &cancelled_expected);
    history(&first_target, &first_lines);
    history(&local_target, &local_expected);
    for (destination, lines) in &multi_reports {
        let expected = lines.iter().map(String::as_str).collect::<Vec<_>>();
        history(destination, &expected);
    }
    action("win.batch-copy-result");
    check_report(&later_target, &second_lines);
    assert_eq!(
        fs::read(cancel_target.join("published.txt")).unwrap(),
        b"published before cancellation"
    );
    assert_eq!(
        fs::read(cancel_source.join(cancelled_folder).join("payload")).unwrap(),
        b"cancelled tree source"
    );
    assert_eq!(
        fs::read(cancel_source.join("not-started.txt")).unwrap(),
        b"not started source"
    );
    navigate(&elsewhere);
    open_history(&first_target);
    let first_panel = report().unwrap();
    let open_destination = |panel: &gtk::Window| {
        let button = descendants(panel.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.widget_name() == "jwm-files-batch-open-destination").then_some(button)
            })
            .unwrap();
        button.emit_clicked();
    };
    open_destination(&first_panel);
    until(
        || {
            !first_panel.is_visible()
                && window.title().as_deref()
                    == Some(crate::browser_title(first_target.as_os_str()).as_str())
                && rows.n_items() == 2
        },
        "an older report opened its exact original native destination in the owner tab",
    );
    let opened_names = (0..rows.n_items())
        .map(|row| rows.native_name_at(row).unwrap())
        .collect::<Vec<_>>();
    assert!(opened_names.contains(&std::ffi::OsString::from("first-good.txt")));
    assert!(opened_names.contains(&raw_conflict.to_owned()));
    action("win.batch-copy-result");
    check_report(&later_target, &second_lines);
    navigate(&elsewhere);
    let original_target = fs::metadata(&first_target).unwrap();
    let held_target = fixture.0.join("held-original-target");
    fs::rename(&first_target, &held_target).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&first_target)
        .unwrap();
    fs::write(
        first_target.join("replacement-only"),
        b"replacement directory guard",
    )
    .unwrap();
    fn contains_replacement(model: &impl IsA<gio::ListModel>) -> bool {
        (0..model.n_items()).any(|row| {
            model
                .item(row)
                .and_downcast::<glib::BoxedAnyObject>()
                .is_some_and(|item| {
                    item.borrow::<row_model::RowPresentation>().name == "replacement-only"
                })
        })
    }
    let replacement_seen = Rc::new(Cell::new(false));
    list.connect_model_notify({
        let replacement_seen = replacement_seen.clone();
        move |list| {
            if list
                .model()
                .is_some_and(|model| contains_replacement(&model))
            {
                replacement_seen.set(true);
            }
        }
    });
    selection.connect_items_changed({
        let replacement_seen = replacement_seen.clone();
        move |model, _, _, _| {
            if contains_replacement(model) {
                replacement_seen.set(true);
            }
        }
    });
    let guard_row = (0..rows.n_items())
        .find(|row| rows.native_name_at(*row).as_deref() == Some(std::ffi::OsStr::new("guard")))
        .unwrap();
    selection.select_item(guard_row, true);
    open_history(&first_target);
    let changed_panel = report().unwrap();
    open_destination(&changed_panel);
    until(
        || {
            named_labels(&window, "jwm-files-directory-status")
                .iter()
                .any(|label| label.text() == "记录中的目标目录已变化或不可访问。")
        },
        "the report's directory witness refused a same-path replacement",
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(elsewhere.as_os_str()).as_str())
    );
    assert_eq!(rows.n_items(), 1);
    assert_eq!(
        rows.native_name_at(0).as_deref(),
        Some(std::ffi::OsStr::new("guard"))
    );
    assert!(
        !replacement_seen.get(),
        "replacement rows leaked through a provisional or committed model"
    );
    assert_eq!(
        fs::read(first_target.join("replacement-only")).unwrap(),
        b"replacement directory guard"
    );
    fs::write(
        elsewhere.join("a-watch-after-refusal.txt"),
        b"automatic update after a refused visit",
    )
    .unwrap();
    until(
        || {
            rows.n_items() == 2
                && rows.native_name_at(0).as_deref()
                    == Some(std::ffi::OsStr::new("a-watch-after-refusal.txt"))
        },
        "the original view's watch automatically observed a new first row after the failed visit",
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(elsewhere.as_os_str()).as_str())
    );
    assert_eq!(
        crate::selection::positions(&selection.selection())
            .map(|row| rows.native_name_at(row).unwrap())
            .collect::<Vec<_>>(),
        [std::ffi::OsString::from("guard")]
    );
    assert!(!replacement_seen.get());
    let held_replacement = fixture.0.join("held-replacement-target");
    fs::rename(&first_target, &held_replacement).unwrap();
    fs::rename(&held_target, &first_target).unwrap();
    open_history(&first_target);
    let restored_panel = report().unwrap();
    open_destination(&restored_panel);
    until(
        || {
            !restored_panel.is_visible()
                && window.title().as_deref()
                    == Some(crate::browser_title(first_target.as_os_str()).as_str())
                && rows.n_items() == 2
        },
        "restoring the original destination inode made the same historical action valid again",
    );
    let restored_target = fs::metadata(&first_target).unwrap();
    assert_eq!(
        (restored_target.dev(), restored_target.ino()),
        (original_target.dev(), original_target.ino())
    );
    assert!(!replacement_seen.get());
    assert_eq!(
        fs::read(first_target.join("first-good.txt")).unwrap(),
        b"first batch good"
    );
    action("win.batch-copy-result");
    check_report(&later_target, &second_lines);
    navigate(&elsewhere);
    if let Ok(original_birth) = original_target.created() {
        let guard_row = (0..rows.n_items())
            .find(|row| rows.native_name_at(*row).as_deref() == Some(std::ffi::OsStr::new("guard")))
            .unwrap();
        selection.select_item(guard_row, true);
        assert_eq!(first_target.parent(), Some(fixture.0.as_path()));
        let owned = fs::symlink_metadata(&first_target).unwrap();
        assert!(owned.file_type().is_dir());
        assert_eq!(owned.uid(), fs::metadata(&fixture.0).unwrap().uid());
        assert_eq!(
            (owned.dev(), owned.ino()),
            (original_target.dev(), original_target.ino())
        );
        let mut children = fs::read_dir(&first_target)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        children.sort();
        let mut expected_children = vec![
            std::ffi::OsString::from("first-good.txt"),
            raw_conflict.to_owned(),
        ];
        expected_children.sort();
        assert_eq!(children, expected_children);
        fs::remove_dir_all(&first_target).unwrap();
        let mut reused = None;
        for attempt in 1..=64 {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&first_target)
                .unwrap();
            let candidate = fs::metadata(&first_target).unwrap();
            let same_inode = (candidate.dev(), candidate.ino())
                == (original_target.dev(), original_target.ino());
            if let Ok(birth) = candidate.created()
                && same_inode
                && birth != original_birth
            {
                reused = Some((attempt, birth));
                break;
            }
            if same_inode {
                fs::remove_dir(&first_target).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            } else {
                fs::rename(
                    &first_target,
                    fixture.0.join(format!("held-reuse-candidate-{attempt}")),
                )
                .unwrap();
            }
        }
        if let Some((attempt, birth)) = reused {
            fs::write(
                first_target.join("replacement-only"),
                b"recycled inode guard",
            )
            .unwrap();
            open_history(&first_target);
            let recycled_panel = report().unwrap();
            open_destination(&recycled_panel);
            until(
                || {
                    named_labels(&window, "jwm-files-directory-status")
                        .iter()
                        .any(|label| label.text() == "记录中的目标目录已变化或不可访问。")
                },
                "the historical birth witness refused an actually recycled target inode",
            );
            assert_eq!(
                window.title().as_deref(),
                Some(crate::browser_title(elsewhere.as_os_str()).as_str())
            );
            assert_eq!(rows.n_items(), 2);
            assert_eq!(
                crate::selection::positions(&selection.selection())
                    .map(|row| rows.native_name_at(row).unwrap())
                    .collect::<Vec<_>>(),
                [std::ffi::OsString::from("guard")]
            );
            assert!(
                !replacement_seen.get(),
                "a reused inode leaked replacement rows into the view"
            );
            assert_eq!(
                fs::read(first_target.join("replacement-only")).unwrap(),
                b"recycled inode guard"
            );
            fs::write(
                elsewhere.join("a-watch-after-recycle.txt"),
                b"automatic update after a recycled inode refusal",
            )
            .unwrap();
            until(
                || {
                    rows.n_items() == 3
                        && (0..rows.n_items()).any(|row| {
                            rows.native_name_at(row).as_deref()
                                == Some(std::ffi::OsStr::new("a-watch-after-recycle.txt"))
                        })
                },
                "the original watch survived an independent recycled-inode refusal",
            );
            assert_eq!(
                window.title().as_deref(),
                Some(crate::browser_title(elsewhere.as_os_str()).as_str())
            );
            assert_eq!(
                crate::selection::positions(&selection.selection())
                    .map(|row| rows.native_name_at(row).unwrap())
                    .collect::<Vec<_>>(),
                [std::ffi::OsString::from("guard")]
            );
            assert!(!replacement_seen.get());
            action("win.batch-copy-result");
            check_report(&later_target, &second_lines);
            println!(
                "GTK4 batch destination recycled inode: attempt {attempt}, dev {}, ino {}, birth {original_birth:?} -> {birth:?}, refused without opening replacement",
                original_target.dev(),
                original_target.ino()
            );
        } else {
            println!(
                "GTK4 batch destination recycled inode: optional filesystem subcase not exercised within 64 allocations"
            );
        }
    } else {
        println!(
            "GTK4 batch destination recycled inode: optional filesystem subcase unavailable without creation timestamps"
        );
    }
    let ancestor = fixture.0.join("watch-ancestor");
    let child = ancestor.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("original-marker.txt"), b"original watched inode").unwrap();
    navigate(&child);
    selection.select_all();
    let original_child = jwm_file_core::DirectoryHandle::open(&child).unwrap();
    let probe = jwm_file_core::DirectoryWatch::new(&original_child).unwrap();
    let held_ancestor = fixture.0.join("held-watch-ancestor");
    fs::rename(&ancestor, &held_ancestor).unwrap();
    fs::create_dir_all(&child).unwrap();
    fs::write(
        child.join("replacement-only"),
        b"explicit refresh replacement",
    )
    .unwrap();
    fs::write(
        held_ancestor.join("child/original-dirty.txt"),
        b"dirty event on the original child",
    )
    .unwrap();
    assert_eq!(
        probe.read_change().unwrap(),
        jwm_file_core::DirectoryChange::Dirty
    );
    until(
        || {
            named_labels(&window, "jwm-files-directory-status")
                .iter()
                .any(|label| label.text() == "目录已移动或不可用，请刷新或重新打开。")
        },
        "an automatic Dirty refresh refused a directory rebound through a renamed ancestor",
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(child.as_os_str()).as_str())
    );
    assert_eq!(rows.n_items(), 1);
    assert_eq!(
        rows.native_name_at(0).as_deref(),
        Some(std::ffi::OsStr::new("original-marker.txt"))
    );
    assert!(selection.selection().is_empty());
    assert!(
        !replacement_seen.get(),
        "the automatic refresh leaked same-path replacement rows"
    );
    let refresh = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let button = widget.downcast::<gtk::Button>().ok()?;
            (button.action_name().as_deref() == Some("win.refresh")).then_some(button)
        })
        .unwrap();
    refresh.emit_clicked();
    until(
        || {
            rows.n_items() == 1
                && rows.native_name_at(0).as_deref()
                    == Some(std::ffi::OsStr::new("replacement-only"))
        },
        "explicit Refresh accepted the new directory at the displayed route",
    );
    assert!(
        replacement_seen.get(),
        "the preview observer must detect the explicitly accepted replacement too"
    );
    fs::write(
        child.join("watched-after-explicit.txt"),
        b"new view watch is active",
    )
    .unwrap();
    until(
        || {
            rows.n_items() == 2
                && (0..rows.n_items()).any(|row| {
                    rows.native_name_at(row).as_deref()
                        == Some(std::ffi::OsStr::new("watched-after-explicit.txt"))
                })
        },
        "the explicitly accepted directory continued automatic updates",
    );
    assert_eq!(
        fs::read(held_ancestor.join("child/original-marker.txt")).unwrap(),
        b"original watched inode"
    );
    assert_eq!(
        fs::read(child.join("replacement-only")).unwrap(),
        b"explicit refresh replacement"
    );
    window.close();
    println!(
        "GTK4 batch history: queued batches retained exact older target and raw per-item details after a newer report replaced latest"
    );
    println!(
        "GTK4 batch history: published, cancelled and not-started outcomes survived a later successful batch without rollback"
    );
    println!(
        "GTK4 batch history: multi-parent copy and cut reports distinguished identical native basenames by exact source paths"
    );
    println!(
        "GTK4 local queued cut: replacement before source capture became an exact refusal while verified items moved and old source inodes stayed intact"
    );
    println!(
        "GTK4 batch destination: old reports opened exact native directories, refused replacement previews and preserved the latest report scope"
    );
    println!(
        "GTK4 batch destination: failed historical visits kept the original directory watch and exact selection alive through automatic updates"
    );
    println!(
        "GTK4 automatic refresh: ancestor rebinding produced Dirty, preserved original rows until explicit Refresh and then watched the accepted replacement"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_ordinary_batch_copy_locates_only_published_outputs() {
    use std::collections::HashSet;
    use std::ffi::OsStr;
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("ordinary-copy-source");
    let target = fixture.0.join("ordinary-copy-target");
    let elsewhere = fixture.0.join("elsewhere");
    for path in [&source, &target, &elsewhere] {
        fs::create_dir(path).unwrap();
    }
    let regular = OsStr::from_bytes(b"regular-%\x80.txt");
    let folder = OsStr::from_bytes(b"folder-%\x81");
    let link = OsStr::from_bytes(b"link-%\x82");
    let conflict = OsStr::from_bytes(b"occupied-%\x83.txt");
    let link_target = PathBuf::from(OsStr::from_bytes(b"missing-%\x84"));
    fs::write(source.join(regular), b"ordinary published file").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(
        source.join(folder).join("nested"),
        b"ordinary published tree",
    )
    .unwrap();
    std::os::unix::fs::symlink(&link_target, source.join(link)).unwrap();
    fs::write(source.join(conflict), b"source conflict must remain").unwrap();
    fs::write(target.join(conflict), b"existing target sentinel").unwrap();
    let sentinel = fs::metadata(target.join(conflict)).unwrap();
    fs::write(elsewhere.join("keep"), b"elsewhere marker").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.OrdinaryCopyLocateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    let directory_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path, count: u32| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && directory_status.text() != "正在读取目录…"
            },
            "exact ordinary-copy location committed",
        )
    };
    let navigate = |path: &Path, count: u32| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    at(&source, 4);
    selection.select_all();
    action("win.copy-file");
    let clipboard_paths = copy_ui::clipboard_source_paths(&buffer)
        .into_iter()
        .collect::<HashSet<_>>();
    assert_eq!(
        clipboard_paths,
        std::iter::once(source.clone())
            .chain(
                [regular, folder, link, conflict]
                    .into_iter()
                    .map(|name| source.join(name))
            )
            .collect::<HashSet<_>>()
    );
    navigate(&target, 1);
    action("win.show-grid");
    action("win.paste-file");
    until(
        || {
            model.n_items() == 4
                && directory_status.text() != "正在读取目录…"
                && operation_status.text().contains("批量复制")
        },
        "ordinary mixed batch completed",
    );
    assert_eq!(
        fs::read(target.join(regular)).unwrap(),
        b"ordinary published file"
    );
    assert_eq!(
        fs::read(target.join(folder).join("nested")).unwrap(),
        b"ordinary published tree"
    );
    let state_home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let root = jwm_file_core::open_files_operation_state_root(
        Some(&fixture.0),
        state_home.as_deref(),
        false,
    )
    .unwrap();
    let store = jwm_file_ops::OperationStore::open_existing(&root)
        .unwrap()
        .unwrap();
    let completed_folder = || {
        store
            .list(jwm_file_ops::OperationId(0), 20)
            .unwrap()
            .into_iter()
            .find(|record| {
                record.intent.kind == jwm_file_ops::OperationKind::CopyTree
                    && record.intent.sources[0].path == source.join(folder)
                    && record.state == jwm_file_ops::OperationState::Completed
            })
    };
    until(
        || completed_folder().is_some(),
        "ordinary folder copy stored its final receipt",
    );
    let record = completed_folder().unwrap();
    let evidence = record.tree_copy.unwrap();
    assert!(evidence.synced);
    assert_eq!((evidence.stage.completed, evidence.stage.entries), (1, 1));
    assert_eq!(
        record.namespace_output.unwrap().identity,
        evidence.stage.tree_identity
    );
    assert!(
        fs::symlink_metadata(target.join(link))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(target.join(link)).unwrap(), link_target);
    assert_eq!(
        fs::read(target.join(conflict)).unwrap(),
        b"existing target sentinel"
    );
    assert_eq!(
        fs::metadata(target.join(conflict)).unwrap().ino(),
        sentinel.ino()
    );
    assert_eq!(
        fs::read(source.join(conflict)).unwrap(),
        b"source conflict must remain"
    );
    assert_eq!(
        copy_ui::clipboard_source_paths(&buffer)
            .into_iter()
            .collect::<HashSet<_>>(),
        clipboard_paths
    );
    action("win.batch-copy-result");
    let mut report = None;
    until(
        || {
            report = app.windows().into_iter().find(|w| {
                w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
            });
            report.is_some()
        },
        "ordinary copy result report opened",
    );
    let report = report.unwrap();
    let locate = descendants(report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-locate-copies")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    let body = descendants(report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-report")
        .unwrap()
        .downcast::<gtk::TextView>()
        .unwrap();
    let text = body.buffer();
    let text = text.text(&text.start_iter(), &text.end_iter(), true);
    assert!(
        text.contains(&jwm_file_core::display_native_name(conflict)) && text.contains("同名"),
        "conflicting original has no publication: {text}"
    );
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    until(
        || locate.is_mapped(),
        "ordinary copy locate button available",
    );
    locate.emit_clicked();
    at(&target, 4);
    let published = HashSet::from([
        regular.to_os_string(),
        folder.to_os_string(),
        link.to_os_string(),
    ]);
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    until(
        || selected() == published,
        "only successful ordinary batch outputs selected",
    );
    assert!(!selected().contains(conflict));
    assert!(
        descendants(window.upcast_ref())
            .into_iter()
            .any(|w| w.is_mapped() && w.is::<gtk::GridView>()),
        "ordinary copy locate preserves grid"
    );
    assert_eq!(
        fs::read(target.join(conflict)).unwrap(),
        b"existing target sentinel"
    );
    assert_eq!(
        fs::read_dir(&target).unwrap().count(),
        4,
        "no unexpected sibling or stage"
    );
    window.close();
    println!(
        "GTK4 ordinary batch locate: published raw file/folder/dangling link selected, existing target excluded, grid and copy clipboard retained"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_batch_locates_verified_moved_projects() {
    use std::collections::HashSet;
    use std::ffi::OsStr;
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("ordinary-move-source");
    let target = fixture.0.join("ordinary-move-target");
    let elsewhere = fixture.0.join("elsewhere");
    for path in [&source, &target, &elsewhere] {
        fs::create_dir(path).unwrap();
    }
    let regular = OsStr::from_bytes(b"regular-%\x80.txt");
    let folder = OsStr::from_bytes(b"folder-%\x81");
    let link = OsStr::from_bytes(b"link-%\x82");
    let conflict = OsStr::from_bytes(b"occupied-%\x83.txt");
    let link_target = PathBuf::from(OsStr::from_bytes(b"missing-%\x84"));
    fs::write(source.join(regular), b"ordinary published file").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(
        source.join(folder).join("nested"),
        b"ordinary published tree",
    )
    .unwrap();
    std::os::unix::fs::symlink(&link_target, source.join(link)).unwrap();
    fs::write(source.join(conflict), b"source conflict must remain").unwrap();
    fs::write(target.join(conflict), b"existing target sentinel").unwrap();
    let sentinel = fs::metadata(target.join(conflict)).unwrap();
    fs::write(elsewhere.join("keep"), b"elsewhere marker").unwrap();
    let identities = [regular, folder, link]
        .into_iter()
        .map(|name| {
            let metadata = fs::symlink_metadata(source.join(name)).unwrap();
            (name.to_os_string(), (metadata.dev(), metadata.ino()))
        })
        .collect::<Vec<_>>();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.VerifiedMoveLocateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection
        .model()
        .and_downcast::<row_model::FileRowModel>()
        .unwrap();
    let directory_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path, count: u32| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && directory_status.text() != "正在读取目录…"
            },
            "exact ordinary-copy location committed",
        )
    };
    let navigate = |path: &Path, count: u32| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    at(&source, 4);
    selection.select_all();
    action("win.cut-file");
    let clipboard_paths = copy_ui::clipboard_source_paths(&buffer)
        .into_iter()
        .collect::<HashSet<_>>();
    assert_eq!(
        clipboard_paths,
        std::iter::once(source.clone())
            .chain(
                [regular, folder, link, conflict]
                    .into_iter()
                    .map(|name| source.join(name))
            )
            .collect::<HashSet<_>>()
    );
    navigate(&target, 1);
    action("win.show-grid");
    action("win.paste-file");
    until(
        || {
            model.n_items() == 4
                && directory_status.text() != "正在读取目录…"
                && operation_status.text().contains("批量移动")
        },
        "ordinary mixed batch completed",
    );
    assert_eq!(
        fs::read(target.join(regular)).unwrap(),
        b"ordinary published file"
    );
    assert_eq!(
        fs::read(target.join(folder).join("nested")).unwrap(),
        b"ordinary published tree"
    );
    assert!(
        fs::symlink_metadata(target.join(link))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(target.join(link)).unwrap(), link_target);
    assert_eq!(
        fs::read(target.join(conflict)).unwrap(),
        b"existing target sentinel"
    );
    assert_eq!(
        fs::metadata(target.join(conflict)).unwrap().ino(),
        sentinel.ino()
    );
    assert_eq!(
        fs::read(source.join(conflict)).unwrap(),
        b"source conflict must remain"
    );
    for (name, identity) in &identities {
        let metadata = fs::symlink_metadata(target.join(name)).unwrap();
        assert_eq!(
            (metadata.dev(), metadata.ino()),
            *identity,
            "same-volume move preserves native identity"
        );
        assert!(
            fs::symlink_metadata(source.join(name)).is_err(),
            "published move removes only the observed original source"
        );
    }
    action("win.batch-copy-result");
    let mut report = None;
    until(
        || {
            report = app.windows().into_iter().find(|w| {
                w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
            });
            report.is_some()
        },
        "ordinary copy result report opened",
    );
    let report = report.unwrap();
    let locate = descendants(report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-locate-moved")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    assert_eq!(locate.label().as_deref(), Some("定位已移动项目"));
    let body = descendants(report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-report")
        .unwrap()
        .downcast::<gtk::TextView>()
        .unwrap();
    let text = body.buffer();
    let text = text.text(&text.start_iter(), &text.end_iter(), true);
    assert!(
        text.contains(&jwm_file_core::display_native_name(conflict)) && text.contains("同名"),
        "conflicting original has no publication: {text}"
    );
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    until(
        || locate.is_mapped(),
        "ordinary copy locate button available",
    );
    locate.emit_clicked();
    at(&target, 4);
    let published = HashSet::from([
        regular.to_os_string(),
        folder.to_os_string(),
        link.to_os_string(),
    ]);
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    until(
        || selected() == published,
        "only successful ordinary batch outputs selected",
    );
    assert!(!selected().contains(conflict));
    assert!(
        descendants(window.upcast_ref())
            .into_iter()
            .any(|w| w.is_mapped() && w.is::<gtk::GridView>()),
        "ordinary copy locate preserves grid"
    );
    assert_eq!(
        fs::read(target.join(conflict)).unwrap(),
        b"existing target sentinel"
    );
    assert_eq!(
        fs::read_dir(&target).unwrap().count(),
        4,
        "no unexpected sibling or stage"
    );
    action("win.batch-copy-result");
    let mut stale_report = None;
    until(
        || {
            stale_report = app.windows().into_iter().find(|w| {
                w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
            });
            stale_report.is_some()
        },
        "moved report reopened for stale witness",
    );
    let stale_report = stale_report.unwrap();
    let stale_locate = descendants(stale_report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-locate-moved")
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    let before = selected();
    let title = window.title();
    let held = fixture.0.join("held-moved-original");
    fs::rename(target.join(regular), &held).unwrap();
    fs::write(target.join(regular), b"same-name replacement must stay").unwrap();
    until(
        || stale_locate.is_mapped(),
        "stale moved locate button mapped",
    );
    stale_locate.emit_clicked();
    until(
        || directory_status.text() == "移动结果已变化，无法定位。",
        "same-name moved replacement refused",
    );
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(window.title(), title);
    assert_eq!(model.n_items(), 1);
    assert_eq!(selected(), before);
    assert!(
        descendants(window.upcast_ref())
            .into_iter()
            .any(|w| w.is_mapped() && w.is::<gtk::GridView>())
    );
    assert_eq!(fs::read(&held).unwrap(), b"ordinary published file");
    assert_eq!(
        fs::metadata(&held).unwrap().ino(),
        identities
            .iter()
            .find(|(name, _)| name == regular)
            .unwrap()
            .1
            .1
    );
    assert_eq!(
        fs::read(target.join(regular)).unwrap(),
        b"same-name replacement must stay"
    );
    window.close();
    println!(
        "GTK4 verified moved locate: exact same-volume native file/folder/link identities selected, conflict excluded, stale result refused without changing the view"
    );
}
