//! Archive operations use the committed rows and the window's transfer queue.
use crate::{
    MutationOutcome, Shared,
    context_scope::Scope,
    copy_ui,
    row_model::FileRowModel,
    selection,
    transfer_queue::{self, Job},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{COPY_BATCH_LIMIT, FileEntry, FileKind, archive_output_name};
use std::io;

pub(super) const EXTRACT: &str = "解压";
pub(super) const COMPRESS: &str = "压缩";

#[derive(Clone, Copy)]
pub(super) enum Action {
    Extract,
    Compress,
    CompressZip,
}

impl Action {
    pub(super) const ALL: [Self; 3] = [Self::Extract, Self::Compress, Self::CompressZip];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Extract => "extract-archive",
            Self::Compress => "create-tar-gz",
            Self::CompressZip => "create-zip",
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Extract => EXTRACT,
            Self::Compress | Self::CompressZip => COMPRESS,
        }
    }

    pub(super) fn accepts(self, entries: &[FileEntry], selected: &gtk::Bitset) -> bool {
        if selected.is_empty()
            || selected.maximum() as usize >= entries.len()
            || selected.size() > COPY_BATCH_LIMIT as u64
        {
            return false;
        }
        match self {
            Self::Extract => {
                let entry = &entries[selected.minimum() as usize];
                selected.size() == 1
                    && entry.kind == FileKind::Regular
                    && entry.identity.is_some()
                    && archive_output_name(&entry.name).is_some()
            }
            Self::Compress | Self::CompressZip => selection::positions(selected).all(|position| {
                let entry = &entries[position as usize];
                matches!(entry.kind, FileKind::Regular | FileKind::Directory)
                    && entry.identity.is_some()
            }),
        }
    }

    pub(super) fn append(self, menu: &gio::Menu, group: &str) {
        let label = match self {
            Self::Extract => "解压到当前文件夹",
            Self::Compress => "压缩为 .tar.gz",
            Self::CompressZip => "压缩为 .zip",
        };
        menu.append(Some(label), Some(&format!("{group}.{}", self.name())));
    }

    fn job(
        self,
        app: &gtk::Application,
        state: &Shared,
        selection: &gtk::MultiSelection,
    ) -> Result<Job, String> {
        let browser = state.borrow();
        let model = selection.model().and_downcast::<FileRowModel>();
        if model.is_none_or(|model| Scope::observe(&browser, &model).is_none()) {
            return Err("当前目录尚未就绪。".into());
        }
        let selected = selection.selection();
        if !self.accepts(&browser.entries, &selected) {
            return Err(match self {
                Self::Extract => "请选择一个支持解压的压缩文件。".into(),
                Self::Compress | Self::CompressZip => {
                    format!("请选择 1 至 {COPY_BATCH_LIMIT} 个普通文件或文件夹。")
                }
            });
        }
        let entries: Vec<_> = selection::positions(&selected)
            .map(|position| browser.entries[position as usize].clone())
            .collect();
        let parent = browser.parent.clone().ok_or("当前目录尚未就绪。")?;
        let path = browser.path().clone();
        if entries
            .iter()
            .any(|entry| crate::device_release::is_preparing(&path.join(&entry.name)))
        {
            return Err(crate::device_release::PREPARING.into());
        }
        let detail = if let [entry] = entries.as_slice() {
            crate::trash_ui::display_path(path.join(&entry.name).as_os_str())
        } else {
            format!(
                "{} 中的 {} 个项目",
                crate::trash_ui::display_path(path.as_os_str()),
                entries.len()
            )
        };
        let operation = self.operation();
        let operations = browser.copy_operations.clone();
        // Closing the last window cancels active work. Keep the application
        // alive until its worker has reaped the decoder and removed staging.
        let hold = app.hold();
        let (worker_lifetime, released) = futures_channel::oneshot::channel::<()>();
        glib::spawn_future_local(async move {
            let _ = released.await;
            drop(hold);
        });
        Ok(Job {
            parent: parent.clone(),
            path: path.clone(),
            operation,
            initial_status: format!("正在{operation}：{detail}"),
            detail,
            run: Box::new(move |cancel, progress| {
                use jwm_file_core::ArchivePublicationEvidence;
                use jwm_file_ops::{
                    Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
                    OperationIntent, OperationKind, canonical_journal_parent,
                };
                let _worker_lifetime = worker_lifetime;
                let canonical_parent =
                    canonical_journal_parent(&parent).map_err(|error| error.to_string())?;
                let intent = OperationIntent {
                    kind: match self {
                        Self::Extract => OperationKind::ExtractArchive,
                        _ => OperationKind::CompressArchive,
                    },
                    sources: entries
                        .iter()
                        .map(|entry| FileReference {
                            path: canonical_parent.join(&entry.name),
                            identity: entry.identity.expect("observed archive source"),
                        })
                        .collect(),
                    destination: Some(Destination {
                        directory: FileReference {
                            path: canonical_parent,
                            identity: parent.identity(),
                        },
                        name: None,
                    }),
                };
                let recorded = operations.run_mutation_checkpointed(intent, "归档输出名将在每次发布尝试前单独核实并记录。", |checkpoint| {
                    let before_publish = |name: &std::ffi::OsStr, identity: jwm_file_core::FileIdentity| {
                        checkpoint(jwm_file_ops::MutationCheckpoint::PublicationCandidate(NamespaceOutput { name: name.to_owned(), identity }))
                    };
                    let value = match self {
                        Self::Extract => {
                            let entry = &entries[0];
                            jwm_file_core::extract_archive_checkpointed(&parent, &path, &entry.name,
                                entry.identity.expect("observed archive"), cancel, &before_publish)
                        }
                        Self::Compress => jwm_file_core::create_tar_gz_checkpointed(&parent, &path, &entries, cancel, &before_publish),
                        Self::CompressZip => jwm_file_core::create_zip_checkpointed(&parent, &path, &entries, cancel, &before_publish),
                    };
                    let effect = match &value {
                        Ok(receipt) if matches!(receipt.evidence, ArchivePublicationEvidence::Synced) => MutationEffect::Completed,
                        Ok(_) => MutationEffect::NeedsReview,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => MutationEffect::Cancelled(progress.cancellation_origin()),
                        Err(error) if matches!(error.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported) => MutationEffect::Unchanged,
                        Err(_) => MutationEffect::NeedsReview,
                    };
                    let detail = match &value {
                        Ok(receipt) => {
                            let output = crate::trash_ui::display_path(path.join(&receipt.name).as_os_str());
                            let mut detail = match &receipt.evidence {
                                ArchivePublicationEvidence::Synced => format!("已{operation}到 {output}，输出身份和目录同步已确认。"),
                                ArchivePublicationEvidence::PublishedUnconfirmed(error) => format!("{operation}已发布，输出 {output} 的身份或目录同步待核对：{error}"),
                                ArchivePublicationEvidence::PublicationUnconfirmed(error) => format!("{operation}发布结果待核对，候选输出 {output}：{error}"),
                            };
                            if let Some(stage) = &receipt.staging_remains {
                                detail.push_str(&format!(" 暂存位置 {} 可能保留。", crate::trash_ui::display_path(stage.as_os_str())));
                            }
                            detail
                        }
                        Err(error) => format!("未完成{operation}：{error}"),
                    };
                    let output = match &value {
                        Ok(receipt) if matches!(receipt.evidence, ArchivePublicationEvidence::Synced) => Some(NamespaceOutput { name: receipt.name.clone(), identity: receipt.identity }),
                        _ => None,
                    };
                    (MutationExecution { value, effect, detail }, output)
                })?;
                let warning =
                    crate::trash_ui::journal_warning(recorded.id, recorded.record_error.as_ref());
                match recorded.execution.value {
                    Ok(receipt)
                        if matches!(receipt.evidence, ArchivePublicationEvidence::Synced)
                            && warning.is_none() =>
                    {
                        Ok(MutationOutcome::ArchiveOutput(receipt.name))
                    }
                    Ok(_) => {
                        let mut detail = recorded.execution.detail;
                        if let Some(warning) = warning {
                            detail.push_str(&format!(" {warning}"));
                        }
                        Ok(MutationOutcome::CopyUnverified {
                            detail,
                            target: parent.identity(),
                        })
                    }
                    Err(error) => {
                        let mut message = if error.kind() == io::ErrorKind::Interrupted {
                            format!("已取消{operation}。")
                        } else {
                            format!("无法{operation}：{error}")
                        };
                        if let Some(warning) = warning {
                            message.push_str(&format!(" {warning}"));
                        }
                        Err(message)
                    }
                }
            }),
        })
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    menu: &gio::Menu,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    for command in Action::ALL {
        let action = gio::SimpleAction::new(command.name(), None);
        let (weak_window, state, selection, status) = (
            window.downgrade(),
            state.clone(),
            selection.clone(),
            status.clone(),
        );
        action.connect_activate(move |_, _| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if crate::comparison::has_focus(&window) {
                copy_ui::notice(&status, "请从主文件列表选择项目。");
                return;
            }
            let Some(app) = window.application() else {
                return;
            };
            match command.job(&app, &state, &selection) {
                Ok(job) => {
                    transfer_queue::submit(&state, &status, job);
                }
                Err(error) => copy_ui::notice(&status, &error),
            }
        });
        window.add_action(&action);
        command.append(menu, "win");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::FileIdentity;
    use jwm_file_ops::{OperationId, OperationKind, OperationState, OperationStore};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::PathBuf,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut found = vec![widget.clone()];
        let mut next = widget.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            found.extend(descendants(&child));
        }
        found
    }
    fn until(mut ready: impl FnMut() -> bool, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "archive acceptance timed out: {reason}"
            );
            for _ in 0..16 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    #[test]
    #[ignore = "requires a private X11 or Wayland display with an isolated session bus"]
    fn native_archive_actions_journal_exact_outputs_and_preserve_conflicts() {
        gtk::init().unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-archive-admission-{}-{stamp}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let home = fixture.0.join("home");
        let source = fixture.0.join("source");
        let state = fixture.0.join("state");
        for path in [&home, &source, &state] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(source.join("input.txt"), b"archive source bytes").unwrap();
        fs::write(source.join("input.txt.zip"), b"existing archive sentinel").unwrap();
        let buffer = copy_ui::ClipboardState::with_operations(
            crate::copy_operations::Client::for_profile(&home, Some(state.clone())),
        );
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ArchiveJournalAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(&app, &source, &home, &[], &buffer);
        let window = app.active_window().unwrap();
        let selection = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
            .find_map(|view| view.model().and_downcast::<gtk::MultiSelection>())
            .unwrap();
        let model = selection.model().and_downcast::<FileRowModel>().unwrap();
        let position = |name: &std::ffi::OsStr| {
            (0..model.n_items())
                .find(|position| model.native_name_at(*position).as_deref() == Some(name))
        };
        let directory_status = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-directory-status")
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        let choose = |name: &str| {
            until(
                || {
                    position(std::ffi::OsStr::new(name)).is_some()
                        && directory_status.text() != "正在读取目录…"
                },
                "exact selected source visible",
            );
            selection.unselect_all();
            selection.select_item(position(std::ffi::OsStr::new(name)).unwrap(), true);
        };
        let records = || {
            let root =
                jwm_file_core::open_files_operation_state_root(Some(&home), Some(&state), false)
                    .unwrap();
            let store = OperationStore::open_existing(&root).unwrap().unwrap();
            store.list(OperationId(0), 100).unwrap()
        };
        let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
        choose("input.txt");
        action("win.create-zip");
        until(
            || {
                source.join("input.txt (2).zip").is_file()
                    && position(std::ffi::OsStr::new("input.txt (2).zip")).is_some()
            },
            "ZIP output published and revealed",
        );
        let zip = records();
        assert_eq!(zip.len(), 1);
        assert_eq!(zip[0].intent.kind, OperationKind::CompressArchive);
        assert_eq!(zip[0].state, OperationState::Completed);
        assert!(zip[0].intent.destination.as_ref().unwrap().name.is_none());
        let output = zip[0].namespace_output.as_ref().unwrap();
        assert_eq!(output.name, "input.txt (2).zip");
        let metadata = fs::metadata(source.join(&output.name)).unwrap();
        assert_eq!(
            output.identity,
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino()
            }
        );
        choose("input.txt (2).zip");
        action("win.extract-archive");
        until(
            || {
                source.join("input.txt (2)/input.txt").is_file()
                    && position(std::ffi::OsStr::new("input.txt (2)")).is_some()
            },
            "exact extracted output published",
        );
        choose("input.txt");
        action("win.create-tar-gz");
        until(
            || {
                source.join("input.txt.tar.gz").is_file()
                    && position(std::ffi::OsStr::new("input.txt.tar.gz")).is_some()
            },
            "TAR.GZ output published",
        );
        let all = records();
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].intent.kind, OperationKind::ExtractArchive);
        assert_eq!(
            all.iter()
                .map(|record| record.mutation_progress.publication_attempts)
                .collect::<Vec<_>>(),
            vec![2, 1, 1]
        );
        for record in &all {
            assert_eq!(record.state, OperationState::Completed);
            let output = record.namespace_output.as_ref().unwrap();
            assert_eq!(
                record.mutation_progress.publication_candidate.as_ref(),
                Some(output)
            );
            assert!(record.mutation_progress.publication_attempts > 0);
            assert_eq!(
                record.intent.destination.as_ref().unwrap().directory.path,
                source
            );
            let metadata = fs::metadata(source.join(&output.name)).unwrap();
            assert_eq!(
                output.identity,
                FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino()
                }
            );
        }
        assert_eq!(
            fs::read(source.join("input.txt.zip")).unwrap(),
            b"existing archive sentinel"
        );
        assert_eq!(
            fs::read(source.join("input.txt")).unwrap(),
            b"archive source bytes"
        );
        assert_eq!(
            fs::read(source.join("input.txt (2)/input.txt")).unwrap(),
            b"archive source bytes"
        );
        let status = descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == "jwm-files-operation-status")
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        choose("input.txt.zip");
        action("win.extract-archive");
        until(
            || status.text().starts_with("无法解压"),
            "invalid archive refusal reported",
        );
        let refused = records();
        assert_eq!(refused.len(), 4);
        assert_eq!(refused[3].intent.kind, OperationKind::ExtractArchive);
        assert_eq!(refused[3].state, OperationState::Failed);
        assert!(refused[3].namespace_output.is_none());
        assert_eq!(refused[3].mutation_progress.publication_attempts, 0);
        assert!(refused[3].mutation_progress.publication_candidate.is_none());
        assert_eq!(
            fs::read(source.join("input.txt.zip")).unwrap(),
            b"existing archive sentinel"
        );
        assert_eq!(fs::read_dir(&source).unwrap().count(), 5);
        window.close();
    }
}
