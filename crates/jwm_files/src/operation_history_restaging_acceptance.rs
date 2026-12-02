//! Explicit native consent for a new stage, never automatic recreation.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyDestination, CopySource, DirectoryHandle, FileIdentity, FolderMoveSource,
    MoveCheckpoint, RegularMoveSource, TreeCopyCallbacks, copy_tree_resumable,
    move_folder_across_mounts_resumable_with_receipt,
    move_regular_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, open_files_operation_state_root,
    plan_tree_copy,
};
use jwm_file_ops::{
    Destination, FileReference, MutationCheckpoint, NamespaceOutput, OperationId, OperationIntent,
    OperationKind, OperationService, OperationStore,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const SELECTOR: &str = "operation_history::restaging_acceptance::native_history_restages_only_after_explicit_confirmation";
const CHILD_ROOT: &str = "JWM_HISTORY_RESTAGING_ROOT";
fn raw_target() -> OsString {
    OsString::from_vec(b"../absent-\xff/raw".to_vec())
}
fn present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("lstat {path:?}: {error}"),
    }
}
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut next = root.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let caller = std::panic::Location::caller();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        if Instant::now() >= deadline {
            let labels = gtk::Window::list_toplevels()
                .into_iter()
                .flat_map(|widget| descendants(&widget))
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect::<Vec<_>>();
            panic!("symlink move consent timed out at {caller}; labels {labels:?}");
        }
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn stage_name(record: &jwm_file_ops::OperationRecord) -> &std::ffi::OsStr {
    if let Some(stage) = &record.copy_staging {
        &stage.stage.staging_name
    } else if let Some(tree) = &record.tree_copy {
        &tree.stage.wrapper_name
    } else {
        &record.move_symlink.as_ref().unwrap().stage.wrapper_name
    }
}
#[derive(Debug, Eq, PartialEq)]
struct Entry {
    id: FileIdentity,
    mode: u32,
    links: u64,
    bytes: Vec<u8>,
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, rel: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        let path = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let m = fs::symlink_metadata(&path).unwrap();
        let bytes = if m.file_type().is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else if m.is_file() {
            fs::read(&path).unwrap()
        } else {
            vec![]
        };
        out.insert(
            rel.to_path_buf(),
            Entry {
                id: identity(&path),
                mode: m.mode(),
                links: m.nlink(),
                bytes,
            },
        );
        if m.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &rel.join(entry.unwrap().file_name()), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}
fn old_worker(root: &Path) -> ! {
    let kind = std::env::var("JWM_HISTORY_RESTAGING_KIND").unwrap();
    let target_path = PathBuf::from(std::env::var_os("JWM_HISTORY_RESTAGING_TARGET").unwrap());
    let source_path = root.join("source");
    let parent = DirectoryHandle::open(&source_path).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let source = source_path.join("item");
    let selected = identity(&source);
    let state = open_files_operation_state_root(Some(&root.join("home")), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    if kind == "regular_copy" {
        let database = jwm_file_ops::canonical_journal_parent(&state)
            .unwrap()
            .join("jwm-files-operations-v1/operations.sqlite3");
        let faults = rusqlite::Connection::open(database).unwrap();
        faults.execute_batch("CREATE TRIGGER stop_native_restage_copy BEFORE UPDATE OF observation ON copy_sync_receipt WHEN NEW.observation IS NOT NULL BEGIN SELECT RAISE(ABORT,'native restaging pre-receipt cut'); END;").unwrap();
        let result = service.execute_resumable_local_copy(
            jwm_file_ops::LocalCopyRequest {
                request_key: service.issue_request_key().unwrap(),
                source: CopySource {
                    parent: &parent,
                    displayed_parent: &source_path,
                    name: std::ffi::OsStr::new("item"),
                    expected_file: selected,
                },
                destination: CopyDestination {
                    displayed_parent: &target_path,
                    name: std::ffi::OsStr::new("item"),
                },
                target: &target,
                journal_paths: None,
                cancellation_origin: jwm_file_ops::CancellationOrigin::User,
            },
            &Cancellation::default(),
            &|_| {},
        );
        assert!(!matches!(
            result,
            Ok(jwm_file_ops::LocalCopyOutcome::Completed { .. })
        ));
        assert!(present(&target_path.join("item")));
        std::process::exit(99);
    }
    let intent = OperationIntent {
        kind: if kind == "copy" {
            OperationKind::CopyTree
        } else {
            OperationKind::Move
        },
        sources: vec![FileReference {
            path: source.clone(),
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some("item".into()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "native original stage epoch",
        |persist| {
            if kind == "copy" {
                let plan = plan_tree_copy(&source, selected, &Cancellation::default()).unwrap();
                let checkpoint = |stage: &jwm_file_core::TreeCopyStageCheckpoint| {
                    persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))
                };
                let before_publish = |id| {
                    persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                        name: "item".into(),
                        identity: id,
                    }))
                };
                let after_sync = |_| -> std::io::Result<()> { std::process::exit(99) };
                let value = copy_tree_resumable(
                    &plan,
                    &target,
                    &target_path,
                    std::ffi::OsStr::new("item"),
                    &Cancellation::default(),
                    TreeCopyCallbacks {
                        progress: &|_| {},
                        checkpoint: &checkpoint,
                        before_publish: &before_publish,
                        after_sync: Some(&after_sync),
                    },
                );
                panic!("tree missed cut {value:?}");
            }
            let checkpoint = |event: MoveCheckpoint| {
                if (kind == "move"
                    && matches!(&event, MoveCheckpoint::TreeDestinationSynced { .. }))
                    || (kind == "regular_move"
                        && matches!(&event, MoveCheckpoint::RegularDestinationSynced { .. }))
                    || (kind == "symlink" && matches!(&event, MoveCheckpoint::SymlinkPublished))
                {
                    std::process::exit(99);
                }
                jwm_file_ops::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-device cannot reverse")
                })
            };
            if kind == "move" {
                let value = move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &parent,
                        displayed_parent: &source_path,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("folder missed cut {value:?}")
            } else if kind == "regular_move" {
                let value = move_regular_across_mounts_resumable_with_receipt(
                    RegularMoveSource {
                        parent: &parent,
                        displayed_parent: &source_path,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("file missed cut {value:?}")
            } else {
                let value = move_symlink_across_mounts_resumable_with_receipt(
                    RegularMoveSource {
                        parent: &parent,
                        displayed_parent: &source_path,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("link missed cut {value:?}")
            }
        },
    );
    panic!("native admission failed {result:?}")
}
#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_restages_only_after_explicit_confirmation() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        old_worker(Path::new(&root));
    }
    for kind in ["copy", "move", "symlink", "regular_copy", "regular_move"] {
        run_scenario(kind);
    }
}
fn run_scenario(kind: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-native-restaging-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let source_parent = fixture.0.join("source");
    let target_fixture = Fixture(Path::new("/dev/shm").join(fixture.0.file_name().unwrap()));
    for path in [&home, &source_parent, &target_fixture.0] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let source = source_parent.join("item");
    let target = target_fixture.0.join("item");
    if kind == "symlink" {
        symlink(raw_target(), &source).unwrap();
    } else if kind.starts_with("regular_") {
        fs::write(&source, b"restaged regular bytes").unwrap();
    } else {
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a-file"), b"restaged grouped tree bytes").unwrap();
        fs::hard_link(source.join("a-file"), source.join("b-alias")).unwrap();
        fs::create_dir(source.join("empty")).unwrap();
        symlink(raw_target(), source.join("z-link")).unwrap();
    }
    fs::write(
        target_fixture.0.join("protected"),
        b"target sibling unchanged",
    )
    .unwrap();
    let source_snapshot = snapshot(&source);
    let exit = Command::new("/proc/self/exe")
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_RESTAGING_TARGET", &target_fixture.0)
        .env("JWM_HISTORY_RESTAGING_KIND", kind)
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(99));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let database = jwm_file_ops::canonical_journal_parent(&state)
        .unwrap()
        .join("jwm-files-operations-v1/operations.sqlite3");
    rusqlite::Connection::open(database)
        .unwrap()
        .execute_batch("DROP TRIGGER IF EXISTS stop_native_restage_copy")
        .unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    let old_name = stage_name(&before).to_owned();
    let wrapper = target_fixture.0.join(&old_name);
    if kind == "copy" || kind == "move" {
        fs::remove_dir_all(&target).unwrap();
        let work = wrapper.join("work");
        assert_eq!(
            identity(&work),
            before.tree_copy.as_ref().unwrap().stage.work_identity
        );
        assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
        fs::remove_dir(work).unwrap();
    } else {
        fs::remove_file(&target).unwrap();
    }
    assert_eq!(fs::read_dir(&wrapper).unwrap().count(), 0);
    fs::remove_dir(&wrapper).unwrap();
    assert!(!present(&target) && !wrapper.exists());
    let empty_target = snapshot(&target_fixture.0);
    gtk::init().unwrap();
    let suffix = match kind {
        "copy" => "TreeCopy",
        "move" => "FolderMove",
        "symlink" => "SymlinkMove",
        "regular_copy" => "RegularCopy",
        _ => "RegularMove",
    };
    let app = gtk::Application::builder()
        .application_id(format!("org.jwm.Files.Restaging.{suffix}"))
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let parent = gtk::ApplicationWindow::new(&app);
    operation_history::install(&parent, Arc::new(Client::for_profile(&home, None)));
    parent.present();
    gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
    let popup = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
        .find(|window| window.is_visible() && window.title().as_deref() == Some(TITLE))
        .unwrap();
    let actions = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-restage"
                    && button.label().as_deref() == Some("重新暂存")
            })
            .collect::<Vec<_>>()
    };
    let refresh = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some("返回首页并刷新"))
        .unwrap();
    let status = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-history-status")
        .unwrap();
    let confirmation = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
            .find(|dialog| dialog.is_visible() && dialog.title().as_deref() == Some(RECOVERY_TITLE))
    };
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(snapshot(&target_fixture.0), empty_target);
    assert!(observer.restaging_history(before.id).unwrap().is_empty());
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    let description = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
        .unwrap()
        .text();
    assert!(description.contains(&display_path(source.as_os_str())));
    assert!(description.contains(&display_path(target.as_os_str())));
    assert!(description.contains("重新暂存"));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(snapshot(&target_fixture.0), empty_target);
    assert_eq!(snapshot(&source), source_snapshot);
    assert!(observer.restaging_history(before.id).unwrap().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "重新暂存的操作已完成。");
    let complete = observer.get(before.id).unwrap().unwrap();
    assert_eq!(complete.state, jwm_file_ops::OperationState::Completed);
    assert_eq!(complete.id, before.id);
    assert_eq!(complete.request_key, before.request_key);
    assert_eq!(complete.restaging.as_ref().unwrap().attempts, 1);
    assert_ne!(stage_name(&complete), old_name);
    let history = observer.restaging_history(before.id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].previous_wrapper, old_name);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert!(!wrapper.exists());
    if kind == "copy" || kind == "regular_copy" {
        assert_eq!(snapshot(&source), source_snapshot);
    } else {
        assert!(!present(&source));
    }
    if kind == "symlink" {
        assert_eq!(
            fs::read_link(&target).unwrap().into_os_string(),
            raw_target()
        );
    } else if kind.starts_with("regular_") {
        assert_eq!(fs::read(&target).unwrap(), b"restaged regular bytes");
    } else {
        assert_eq!(
            fs::read(target.join("a-file")).unwrap(),
            b"restaged grouped tree bytes"
        );
        assert_eq!(
            identity(&target.join("a-file")),
            identity(&target.join("b-alias"))
        );
        assert_eq!(fs::read_dir(target.join("empty")).unwrap().count(), 0);
        assert_eq!(
            fs::read_link(target.join("z-link"))
                .unwrap()
                .into_os_string(),
            raw_target()
        );
    }
    let target_snapshot = snapshot(&target);
    assert!(actions().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(complete));
    assert_eq!(observer.restaging_history(before.id).unwrap(), history);
    assert_eq!(snapshot(&target), target_snapshot);
    assert_eq!(
        fs::read(target_fixture.0.join("protected")).unwrap(),
        b"target sibling unchanged"
    );
    popup.close();
    parent.close();
}
