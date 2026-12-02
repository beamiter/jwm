//! Real interrupted directory copy resumed through explicit native history consent.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, TreeCopyCallbacks, copy_tree_resumable,
    file_sha256, open_files_operation_state_root, plan_tree_copy,
};
use jwm_file_ops::{
    Destination, FileReference, MutationCheckpoint, NamespaceOutput, OperationId, OperationIntent,
    OperationKind, OperationService, OperationState, OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    io::Write,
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
const SELECTOR: &str = "operation_history::tree_copy_acceptance::native_history_resumes_directory_copy_after_process_exit";
const CHILD_ROOT: &str = "JWM_HISTORY_TREE_COPY_ACCEPTANCE_ROOT";
const MEMBER_SIZE: u64 = 32 * 1024 * 1024 + 257;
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
    OsString::from_vec(b"target-%\x81.bin".to_vec())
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
    let target_parent = DirectoryHandle::open(root).unwrap();
    let plan = plan_tree_copy(&source, identity(&source), &Cancellation::default()).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let name = target_name();
    let intent = OperationIntent {
        kind: OperationKind::CopyTree,
        sources: vec![FileReference {
            path: source,
            identity: plan.identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.to_path_buf(),
                identity: target_parent.identity(),
            },
            name: Some(name.clone()),
        }),
    };
    let cut = std::env::var("JWM_HISTORY_TREE_COPY_CUT").unwrap();
    let result = service.execute_mutation_checkpointed::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "native interrupted literal directory copy",
        |persist| {
            let checkpoint = |stage: &jwm_file_core::TreeCopyStageCheckpoint| {
                persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))?;
                if cut == "bytes"
                    && stage
                        .member_regular
                        .as_ref()
                        .is_some_and(|member| member.stage.synced_bytes == MEMBER_PREFIX)
                {
                    std::process::exit(73);
                }
                if cut == "partial" && stage.completed == 1 && stage.candidate.is_none() {
                    std::process::exit(73);
                }
                Ok(())
            };
            let before_publish = |identity| {
                persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                    name: name.clone(),
                    identity,
                }))?;
                if cut == "private" {
                    std::process::exit(73);
                }
                Ok(())
            };
            let after_sync = |identity| {
                if cut == "published" {
                    std::process::exit(73);
                }
                persist(MutationCheckpoint::TreeCopySynced(identity))
            };
            let value = copy_tree_resumable(
                &plan,
                &target_parent,
                root,
                &name,
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &|_| {},
                    checkpoint: &checkpoint,
                    before_publish: &before_publish,
                    after_sync: Some(&after_sync),
                },
            );
            panic!("tree missed committed first member: {value:?}")
        },
    );
    panic!("tree admission failed: {result:?}")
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
        if large { 5 } else { 4 }
    );
    if large {
        assert_eq!(
            fs::metadata(path.join("d-large")).unwrap().len(),
            MEMBER_SIZE
        );
    }
}

#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_resumes_directory_copy_after_process_exit() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        interrupted_worker(Path::new(&root));
    }
    for cut in ["partial", "published", "private", "bytes"] {
        run_scenario(cut);
    }
}

fn run_scenario(cut: &str) {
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
    let target = fixture.0.join(target_name());
    for path in [&source, &source.join("b-nested"), &source.join("c-empty")] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    fs::write(source.join("a-first"), b"completed member bytes").unwrap();
    fs::write(source.join("b-nested/payload"), b"nested exact tree bytes").unwrap();
    symlink(
        OsString::from_vec(b"b-nested/payload-\x80".to_vec()),
        source.join("z-link"),
    )
    .unwrap();
    let large_digest = if cut == "bytes" {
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
    } else {
        None
    };
    let source_identity = identity(&source);
    let exit = Command::new(std::env::current_exe().unwrap())
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_TREE_COPY_CUT", cut)
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(73));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Committing);
    let saved = before.tree_copy.as_ref().unwrap();
    assert!(!saved.synced);
    assert!(saved.stage.entries > 1 && saved.stage.candidate.is_none());
    if cut == "partial" || cut == "bytes" {
        if cut == "partial" {
            assert_eq!(saved.stage.completed, 1);
        } else {
            assert!(saved.stage.completed < saved.stage.entries);
        }
        assert!(before.mutation_progress.publication_candidate.is_none());
    } else {
        assert_eq!(saved.stage.completed, saved.stage.entries);
        assert_eq!(before.mutation_progress.publication_attempts, 1);
        assert_eq!(
            before
                .mutation_progress
                .publication_candidate
                .as_ref()
                .unwrap()
                .identity,
            saved.stage.tree_identity
        );
    }
    let private_tree = fixture.0.join(&saved.stage.wrapper_name).join("tree");
    let inner = if cut == "bytes" {
        let nested = saved.stage.member_regular.as_ref().unwrap();
        assert_eq!(nested.stage.synced_bytes, MEMBER_PREFIX);
        assert_eq!(nested.stage.source.metadata.size, MEMBER_SIZE);
        assert!(!nested.gate && nested.synced.is_none());
        let wrapper = fixture.0.join(&saved.stage.wrapper_name);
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
    } else {
        None
    };
    let staged = if cut == "published" {
        let wrapper = fixture.0.join(&saved.stage.wrapper_name);
        assert_eq!(identity(&wrapper), saved.stage.wrapper_identity);
        assert_eq!(identity(&wrapper.join("work")), saved.stage.work_identity);
        fs::remove_dir(wrapper.join("work")).unwrap();
        fs::remove_dir(&wrapper).unwrap();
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
    assert_eq!(target.exists(), cut == "published");
    assert_tree(&source, cut == "bytes");

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id(match cut {
            "partial" => "org.jwm.Files.TreeCopyConsentAcceptance",
            "published" => "org.jwm.Files.TreePublicationConsentAcceptance",
            "bytes" => "org.jwm.Files.TreeMemberBytesConsentAcceptance",
            _ => "org.jwm.Files.PrivateTreePublicationConsentAcceptance",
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
    let action_label = if cut == "partial" || cut == "bytes" {
        "继续复制文件夹"
    } else {
        "继续发布文件夹"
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
    if cut == "partial" {
        assert!(description.contains(&format!(
            "{} / {}",
            saved.stage.completed, saved.stage.entries
        )));
    }
    if cut == "bytes" {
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
    if let Some((member_wrapper, payload, digest)) = &inner {
        let nested = saved.stage.member_regular.as_ref().unwrap();
        assert_eq!(
            identity(&fixture.0.join(&saved.stage.wrapper_name)),
            saved.stage.wrapper_identity
        );
        assert_eq!(
            identity(&fixture.0.join(&saved.stage.wrapper_name).join("work")),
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
    assert_eq!(target.exists(), cut == "published");
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    let success = if cut == "partial" || cut == "bytes" {
        "文件夹复制已完成。"
    } else {
        "文件夹发布已完成。"
    };
    until(|| refresh.is_sensitive() && status.text() == success);
    let completed = observer.get(before.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert_eq!(identity(&target), saved.stage.tree_identity);
    assert_eq!(identity(&target.join(&member)), member_identity);
    assert_eq!(identity(&source), source_identity);
    assert_tree(&target, cut == "bytes");
    assert_tree(&source, cut == "bytes");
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
