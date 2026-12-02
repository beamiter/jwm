//! Real cross-volume directory move resumed through explicit native history consent.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, FileIdentity, FolderMoveSource, MoveCheckpoint,
    file_sha256, move_folder_across_mounts_resumable_with_receipt, open_files_operation_state_root,
};
use jwm_file_ops::{
    Destination, FileReference, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const SELECTOR: &str = "operation_history::folder_move_acceptance::native_history_resumes_directory_move_after_process_exit";
const CHILD_ROOT: &str = "JWM_HISTORY_FOLDER_MOVE_ACCEPTANCE_ROOT";
const MEMBER_SIZE: u64 = 24 * 1024 * 1024 + 257;
const MEMBER_PREFIX: u64 = 16 * 1024 * 1024;
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source_name() -> OsString {
    OsString::from_vec(b"source-%\x80.bin".to_vec())
}
fn target_name() -> OsString {
    source_name()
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
            panic!("directory copy consent timed out at {caller}; labels {labels:?}");
        }
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn interrupted_worker(root: &Path) -> ! {
    let home = root.join("home");
    let source = root.join(source_name());
    let parent = DirectoryHandle::open(root).unwrap();
    let target_path = PathBuf::from(std::env::var_os("JWM_HISTORY_FOLDER_MOVE_TARGET").unwrap());
    let target_parent = DirectoryHandle::open(&target_path).unwrap();
    assert_ne!(parent.identity().device, target_parent.identity().device);
    let selected = identity(&source);
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let name = source_name();
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source,
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target_parent.identity(),
            },
            name: Some(name.clone()),
        }),
    };
    let cut: u8 = std::env::var("JWM_HISTORY_FOLDER_MOVE_HELD")
        .unwrap()
        .parse()
        .unwrap();
    let held_cut = cut != 0;
    let result = service.execute_mutation_reversible::<()>(service.issue_request_key().unwrap(),intent,"native interrupted directory move",|persist| {
        let checkpoint = |event:MoveCheckpoint| {
            let stop = (!held_cut && matches!(&event, MoveCheckpoint::TreeStaging {stage,..} if stage.member_regular.as_ref().is_some_and(|member|member.stage.synced_bytes==MEMBER_PREFIX)))
                || (cut == 2 && matches!(&event, MoveCheckpoint::TreeRetirementAck(receipt) if receipt.ordinal == 0));
            jwm_file_ops::record_move_checkpoint(event,persist,|_| panic!("cross-volume move cannot grant same-mount reversal"))?;
            if stop {std::process::exit(73);}
            Ok(())
        };
        let result = move_folder_across_mounts_resumable_with_receipt(FolderMoveSource {parent:&parent,displayed_parent:root,name:&name,identity:selected},&target_parent,&target_path,&Cancellation::default(),&|progress| {
            if cut == 1 && progress == CopyProgress::Retiring { std::process::exit(73); }
        },&checkpoint);
        panic!("folder move missed durable member cut: {result:?}")
    });
    panic!("folder move admission failed: {result:?}")
}

fn assert_tree(path: &Path, large: bool) {
    assert_eq!(
        fs::read(path.join("a-first")).unwrap(),
        b"completed member bytes"
    );
    assert_eq!(
        fs::read(path.join("b-nested/payload")).unwrap(),
        b"nested exact tree bytes"
    );
    assert_eq!(fs::read_dir(path.join("c-empty")).unwrap().count(), 0);
    assert_eq!(
        fs::read_link(path.join("z-link")).unwrap(),
        PathBuf::from(OsString::from_vec(b"b-nested/payload-\x80".to_vec()))
    );
    assert_eq!(
        fs::read_dir(path).unwrap().count(),
        if large { 6 } else { 5 }
    );
    assert_eq!(
        identity(&path.join("a-first")),
        identity(&path.join("b-nested/a-alias"))
    );
    assert_eq!(
        identity(&path.join("a-first")),
        identity(&path.join("zz-last-alias"))
    );
    if large {
        assert_eq!(
            fs::metadata(path.join("d-large")).unwrap().len(),
            MEMBER_SIZE
        );
    }
}

fn assert_retained_tree(path: &Path, partial: bool) {
    if !partial {
        assert_tree(path, true);
        return;
    }
    assert_eq!(
        fs::read(path.join("a-first")).unwrap(),
        b"completed member bytes"
    );
    assert_eq!(
        fs::read(path.join("b-nested/payload")).unwrap(),
        b"nested exact tree bytes"
    );
    assert_eq!(fs::read_dir(path.join("c-empty")).unwrap().count(), 0);
    assert_eq!(
        fs::metadata(path.join("d-large")).unwrap().len(),
        MEMBER_SIZE
    );
    assert_eq!(
        fs::symlink_metadata(path.join("zz-last-alias"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read_link(path.join("z-link")).unwrap(),
        PathBuf::from(OsString::from_vec(b"b-nested/payload-\x80".to_vec()))
    );
    assert_eq!(
        identity(&path.join("a-first")),
        identity(&path.join("b-nested/a-alias"))
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 5);
}

#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_resumes_directory_move_after_process_exit() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        interrupted_worker(Path::new(&root));
    }
    run_scenario(0);
    run_scenario(1);
    run_scenario(2);
}

fn run_scenario(cut: u8) {
    let held = cut != 0;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-native-tree-copy-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let source = fixture.0.join(source_name());
    let target_fixture = Fixture(Path::new("/dev/shm").join(fixture.0.file_name().unwrap()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&target_fixture.0)
        .unwrap();
    let target_dir = &target_fixture.0;
    if cut == 2 {
        fs::set_permissions(target_dir, fs::Permissions::from_mode(0o1777)).unwrap();
    }
    let target = target_dir.join(target_name());
    for path in [&source, &source.join("b-nested"), &source.join("c-empty")] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::write(source.join("a-first"), b"completed member bytes").unwrap();
    fs::hard_link(source.join("a-first"), source.join("b-nested/a-alias")).unwrap();
    fs::hard_link(source.join("a-first"), source.join("zz-last-alias")).unwrap();
    let external_alias = fixture.0.join("external-source-alias");
    fs::hard_link(source.join("a-first"), &external_alias).unwrap();
    let source_group = identity(&external_alias);
    assert_eq!(fs::metadata(&external_alias).unwrap().nlink(), 4);
    fs::write(source.join("b-nested/payload"), b"nested exact tree bytes").unwrap();
    symlink(
        OsString::from_vec(b"b-nested/payload-\x80".to_vec()),
        source.join("z-link"),
    )
    .unwrap();
    let large_digest = {
        let path = source.join("d-large");
        let mut file = fs::File::create(&path).unwrap();
        let mut buffer = vec![0; 1024 * 1024];
        let mut offset = 0;
        while offset < MEMBER_SIZE {
            let count = buffer.len().min((MEMBER_SIZE - offset) as usize);
            for (index, byte) in buffer[..count].iter_mut().enumerate() {
                *byte = ((offset + index as u64) % 251) as u8;
            }
            file.write_all(&buffer[..count]).unwrap();
            offset += count as u64;
        }
        file.sync_all().unwrap();
        drop(file);
        Some(
            file_sha256(&path, identity(&path), &Cancellation::default())
                .unwrap()
                .hex(),
        )
    };
    let source_identity = identity(&source);
    let source_member_identity = identity(&source.join("d-large"));
    let exit = Command::new("/proc/self/exe")
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_FOLDER_MOVE_TARGET", target_dir)
        .env("JWM_HISTORY_FOLDER_MOVE_HELD", cut.to_string())
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(73));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Committing);
    assert_eq!(before.intent.kind, OperationKind::Move);
    assert!(before.move_tree.is_some());
    let saved = before.tree_copy.as_ref().unwrap();
    assert!(saved.stage.entries > 1 && saved.stage.candidate.is_none());
    let retained_source = if held {
        assert!(saved.synced);
        assert_eq!(saved.stage.completed, saved.stage.entries);
        assert!(saved.stage.member_regular.is_none());
        assert!(!before.move_tree.unwrap().source_retired);
        let binding = before.mutation_progress.move_hold_binding.unwrap();
        assert_eq!(binding.deletion_started, cut == 2);
        if cut == 2 {
            let ledger = before.tree_retirement.as_ref().unwrap();
            assert_eq!(ledger.completed, 1);
            assert!(ledger.pending.is_none());
        }
        let hold = &before
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        assert_eq!(identity(hold), source_identity);
        assert_eq!(identity(hold.parent().unwrap()), binding.hold_parent);
        assert_eq!(identity(&hold.join("d-large")), source_member_identity);
        assert!(!source.exists());
        hold.clone()
    } else {
        assert!(!saved.synced);
        assert!(saved.stage.completed < saved.stage.entries);
        assert!(before.mutation_progress.publication_candidate.is_none());
        assert_eq!(identity(&source), source_identity);
        source.clone()
    };
    let private_tree = target_dir.join(&saved.stage.wrapper_name).join("tree");
    let inner = if held {
        None
    } else {
        let nested = saved.stage.member_regular.as_ref().unwrap();
        assert_eq!(nested.stage.synced_bytes, MEMBER_PREFIX);
        assert_eq!(nested.stage.source.metadata.size, MEMBER_SIZE);
        assert!(!nested.gate && nested.synced.is_none());
        let wrapper = target_dir.join(&saved.stage.wrapper_name);
        assert_eq!(identity(&wrapper), saved.stage.wrapper_identity);
        let work = wrapper.join("work");
        assert_eq!(identity(&work), saved.stage.work_identity);
        let member_wrapper = work.join(&nested.stage.staging_name);
        assert_eq!(identity(&member_wrapper), nested.stage.staging_identity);
        let payload = member_wrapper.join("payload");
        assert_eq!(identity(&payload), nested.stage.payload_identity);
        assert_eq!(fs::metadata(&payload).unwrap().mode() & 0o777, 0o600);
        let digest = file_sha256(
            &payload,
            nested.stage.payload_identity,
            &Cancellation::default(),
        )
        .unwrap()
        .hex();
        Some((member_wrapper, payload, digest))
    };
    let staged = if held {
        target.clone()
    } else {
        private_tree.clone()
    };
    assert_eq!(identity(&staged), saved.stage.tree_identity);
    let member = fs::read_dir(&staged)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let member_identity = identity(&staged.join(&member));
    assert_eq!(target.exists(), held);
    assert_retained_tree(&retained_source, cut == 2);
    assert_eq!(identity(&external_alias), source_group);
    assert_eq!(
        fs::metadata(&external_alias).unwrap().nlink(),
        if cut == 2 { 3 } else { 4 }
    );
    let published_member_identity = held.then(|| identity(&target.join("d-large")));

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id(match cut {
            0 => "org.jwm.Files.FolderMoveBytesConsentAcceptance",
            1 => "org.jwm.Files.HeldFolderMoveConsentAcceptance",
            _ => "org.jwm.Files.PartialFolderRetirementConsentAcceptance",
        })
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
    let action_label = if held {
        "继续移动保留的文件夹"
    } else {
        "继续移动文件夹"
    };
    let actions = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-recover"
                    && button.label().as_deref() == Some(action_label)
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
    let restores = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| button.label().as_deref() == Some("恢复保留的源"))
            .collect::<Vec<_>>()
    };
    if cut == 1 {
        assert_eq!(restores().len(), usize::from(cut == 1));
        assert!(restores()[0].is_sensitive());
    } else if cut == 2 {
        assert!(restores().is_empty());
    }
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
    if held {
        assert!(description.contains(&display_path(retained_source.as_os_str())));
        if cut == 2 {
            assert!(description.contains("已移除并同步 1 /"));
        }
    } else {
        let member = saved.stage.member_regular.as_ref().unwrap();
        assert!(description.contains("当前文件已同步"));
        assert!(
            description.contains(
                glib::format_size_full(member.stage.synced_bytes, glib::FormatSizeFlags::IEC_UNITS)
                    .as_str()
            )
        );
        assert!(
            description.contains(
                glib::format_size_full(
                    member.stage.source.metadata.size,
                    glib::FormatSizeFlags::IEC_UNITS
                )
                .as_str()
            )
        );
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(identity(&staged), saved.stage.tree_identity);
    assert_eq!(identity(&staged.join(&member)), member_identity);
    assert_eq!(identity(&retained_source), source_identity);
    assert_retained_tree(&retained_source, cut == 2);
    assert_eq!(identity(&external_alias), source_group);
    assert_eq!(
        fs::metadata(&external_alias).unwrap().nlink(),
        if cut == 2 { 3 } else { 4 }
    );
    if held {
        assert_eq!(
            identity(&retained_source.join("d-large")),
            source_member_identity
        );
        assert_eq!(
            identity(retained_source.parent().unwrap()),
            before
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .hold_parent
        );
        assert_eq!(
            identity(&target.join("d-large")),
            published_member_identity.unwrap()
        );
        assert_tree(&target, true);
        assert_eq!(restores().len(), usize::from(cut == 1));
    }
    if let Some((member_wrapper, payload, digest)) = &inner {
        let nested = saved.stage.member_regular.as_ref().unwrap();
        assert_eq!(
            identity(&target_dir.join(&saved.stage.wrapper_name)),
            saved.stage.wrapper_identity
        );
        assert_eq!(
            identity(&target_dir.join(&saved.stage.wrapper_name).join("work")),
            saved.stage.work_identity
        );
        assert_eq!(identity(member_wrapper), nested.stage.staging_identity);
        assert_eq!(identity(payload), nested.stage.payload_identity);
        assert_eq!(
            file_sha256(
                payload,
                nested.stage.payload_identity,
                &Cancellation::default()
            )
            .unwrap()
            .hex(),
            *digest
        );
    }
    assert_eq!(target.exists(), held);
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    let success = "文件夹移动已完成。";
    until(|| refresh.is_sensitive() && status.text() == success);
    let completed = observer.get(before.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert_eq!(identity(&target), saved.stage.tree_identity);
    assert_eq!(identity(&target.join(&member)), member_identity);
    assert!(!source.exists());
    assert_tree(&target, true);
    assert_eq!(fs::metadata(target.join("a-first")).unwrap().nlink(), 3);
    assert_eq!(identity(&external_alias), source_group);
    assert_eq!(fs::metadata(&external_alias).unwrap().nlink(), 1);
    assert_eq!(
        fs::read(&external_alias).unwrap(),
        b"completed member bytes"
    );
    if let Some((member_wrapper, payload, _)) = &inner {
        let nested = saved.stage.member_regular.as_ref().unwrap();
        assert_eq!(
            identity(&target.join("d-large")),
            nested.stage.payload_identity
        );
        assert_eq!(
            file_sha256(
                &target.join("d-large"),
                nested.stage.payload_identity,
                &Cancellation::default()
            )
            .unwrap()
            .hex(),
            *large_digest.as_ref().unwrap()
        );
        assert!(!payload.exists() && !member_wrapper.exists());
    }
    assert!(!retained_source.exists());
    assert_eq!(
        file_sha256(
            &target.join("d-large"),
            identity(&target.join("d-large")),
            &Cancellation::default()
        )
        .unwrap()
        .hex(),
        *large_digest.as_ref().unwrap()
    );
    if let Some(expected) = published_member_identity {
        assert_eq!(identity(&target.join("d-large")), expected);
    }
    if held {
        assert!(restores().is_empty());
    }
    assert!(!private_tree.exists());
    assert!(actions().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(completed));
    assert_eq!(identity(&target), saved.stage.tree_identity);
    popup.close();
    parent.close();
}
