//! Native explicit republish from the existing intact hold without restoring its name.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FolderMoveSource, MoveCheckpoint,
    RegularMoveSource, move_folder_across_mounts_resumable_with_receipt,
    move_regular_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, open_files_operation_state_root,
};
use jwm_file_ops::{
    Destination, FileReference, OperationId, OperationIntent, OperationKind, OperationService,
    OperationStore,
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
const SELECTOR: &str = "operation_history::held_republish_acceptance::native_history_republishes_held_sources_only_after_confirmation";
const CHILD_ROOT: &str = "JWM_HISTORY_HELD_REPUBLISH_ROOT";
fn source_name() -> OsString {
    OsString::from_vec(b"held-source-\x80".to_vec())
}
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
    let kind = std::env::var("JWM_HISTORY_HELD_REPUBLISH_KIND").unwrap();
    let target_path = PathBuf::from(std::env::var_os("JWM_HISTORY_HELD_REPUBLISH_TARGET").unwrap());
    let source_path = root.join("source");
    let parent = DirectoryHandle::open(&source_path).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let name = source_name();
    let selected = identity(&source_path.join(&name));
    let state = open_files_operation_state_root(Some(&root.join("home")), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source_path.join(&name),
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some(name.clone()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "native intact held source",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = matches!(
                    &event,
                    MoveCheckpoint::RegularRetirementPrepared(_)
                        | MoveCheckpoint::TreeRetirementPrepared(_)
                        | MoveCheckpoint::SymlinkRetirementPrepared(_)
                );
                jwm_file_ops::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-device cannot reverse")
                })?;
                if stop {
                    std::process::exit(99);
                }
                Ok(())
            };
            let source = RegularMoveSource {
                parent: &parent,
                displayed_parent: &source_path,
                name: &name,
                identity: selected,
            };
            let value = if kind == "tree" {
                move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &parent,
                        displayed_parent: &source_path,
                        name: &name,
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            } else if kind == "symlink" {
                move_symlink_across_mounts_resumable_with_receipt(
                    source,
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            } else {
                move_regular_across_mounts_resumable_with_receipt(
                    source,
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            };
            panic!("held seed missed Prepared: {value:?}")
        },
    );
    panic!("held seed admission: {result:?}")
}
#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_republishes_held_sources_only_after_confirmation() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        old_worker(Path::new(&root));
    }
    for kind in ["regular", "tree", "symlink"] {
        run_scenario(kind);
    }
}
fn run_scenario(kind: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-native-held-republish-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let parent = fixture.0.join("source");
    let target_fixture = Fixture(Path::new("/dev/shm").join(fixture.0.file_name().unwrap()));
    for path in [&home, &parent, &target_fixture.0] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let name = source_name();
    let original = parent.join(&name);
    let target = target_fixture.0.join(&name);
    if kind == "tree" {
        fs::create_dir(&original).unwrap();
        fs::write(original.join("a-file"), b"held grouped tree bytes").unwrap();
        fs::hard_link(original.join("a-file"), original.join("b-alias")).unwrap();
        fs::create_dir(original.join("empty")).unwrap();
        symlink(raw_target(), original.join("z-link")).unwrap();
    } else if kind == "symlink" {
        symlink(raw_target(), &original).unwrap();
    } else {
        fs::write(&original, b"held regular bytes").unwrap();
    }
    let original_id = identity(&original);
    let intact = snapshot(&original);
    fs::write(
        parent.join("foreign"),
        b"unrelated occupant must never be replaced",
    )
    .unwrap();
    let foreign_id = identity(&parent.join("foreign"));
    fs::write(
        target_fixture.0.join("protected"),
        b"target sibling unchanged",
    )
    .unwrap();
    let exit = Command::new("/proc/self/exe")
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_HELD_REPUBLISH_TARGET", &target_fixture.0)
        .env("JWM_HISTORY_HELD_REPUBLISH_KIND", kind)
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(99));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    let hold = before
        .mutation_progress
        .move_retirement
        .as_ref()
        .unwrap()
        .clone();
    assert_eq!(hold.identity, original_id);
    assert_eq!(snapshot(&hold.path), intact);
    assert!(!present(&original));
    assert!(
        !before
            .mutation_progress
            .move_hold_binding
            .unwrap()
            .deletion_started
    );
    if kind == "tree" {
        fs::remove_dir_all(&target).unwrap();
    } else {
        fs::remove_file(&target).unwrap();
    }
    let old_name = stage_name(&before).to_owned();
    let wrapper = target_fixture.0.join(&old_name);
    if wrapper.exists() {
        if kind == "tree" {
            let work = wrapper.join("work");
            assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
            fs::remove_dir(work).unwrap();
        }
        assert_eq!(fs::read_dir(&wrapper).unwrap().count(), 0);
        fs::remove_dir(&wrapper).unwrap();
    }
    fs::rename(parent.join("foreign"), &original).unwrap();
    let foreign = snapshot(&original);
    let empty_target = snapshot(&target_fixture.0);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id(match kind {
            "regular" => "org.jwm.Files.HeldRepublish.Regular",
            "tree" => "org.jwm.Files.HeldRepublish.Tree",
            _ => "org.jwm.Files.HeldRepublish.Symlink",
        })
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let window = gtk::ApplicationWindow::new(&app);
    operation_history::install(&window, Arc::new(Client::for_profile(&home, None)));
    window.present();
    gtk::prelude::WidgetExt::activate_action(&window, "win.operation-history", None).unwrap();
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
                button.widget_name() == "jwm-files-operation-history-held-restage"
                    && button.label().as_deref() == Some("从保留位置重新暂存")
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
    assert_eq!(snapshot(&hold.path), intact);
    assert_eq!(snapshot(&original), foreign);
    assert_eq!(snapshot(&target_fixture.0), empty_target);
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    let text = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
        .unwrap()
        .text();
    assert!(text.contains(&display_path(original.as_os_str())));
    assert!(text.contains(&display_path(target.as_os_str())));
    assert!(text.contains(&display_path(hold.path.as_os_str())));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(snapshot(&hold.path), intact);
    assert_eq!(snapshot(&original), foreign);
    assert_eq!(snapshot(&target_fixture.0), empty_target);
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
    let done = observer.get(before.id).unwrap().unwrap();
    assert_eq!(done.state, jwm_file_ops::OperationState::Completed);
    assert_eq!(done.id, before.id);
    assert_eq!(done.request_key, before.request_key);
    assert!(done.held_restaging.as_ref().unwrap().bound);
    assert_eq!(done.restaging.as_ref().unwrap().attempts, 1);
    assert!(!present(&hold.path));
    assert_eq!(identity(&original), foreign_id);
    assert_eq!(snapshot(&original), foreign);
    assert!(!wrapper.exists());
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    let history = observer.restaging_history(before.id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].previous_wrapper, old_name);
    if kind == "tree" {
        assert_eq!(
            fs::read(target.join("a-file")).unwrap(),
            b"held grouped tree bytes"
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
    } else if kind == "symlink" {
        assert_eq!(
            fs::read_link(&target).unwrap().into_os_string(),
            raw_target()
        );
    } else {
        assert_eq!(fs::read(&target).unwrap(), b"held regular bytes");
    }
    let output = snapshot(&target);
    assert!(actions().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(done));
    assert_eq!(observer.restaging_history(before.id).unwrap(), history);
    assert_eq!(snapshot(&target), output);
    assert_eq!(snapshot(&original), foreign);
    assert_eq!(
        fs::read(target_fixture.0.join("protected")).unwrap(),
        b"target sibling unchanged"
    );
    popup.close();
    window.close();
}
