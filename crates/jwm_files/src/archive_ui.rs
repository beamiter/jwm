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
        if !model.is_some_and(|model| Scope::observe(&browser, &model).is_some()) {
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
            run: Box::new(move |cancel, _| {
                let _worker_lifetime = worker_lifetime;
                let result = match self {
                    Self::Extract => {
                        let entry = &entries[0];
                        jwm_file_core::extract_archive(
                            &parent,
                            &path,
                            &entry.name,
                            entry.identity.expect("observed archive"),
                            cancel,
                        )
                    }
                    Self::Compress => {
                        jwm_file_core::create_tar_gz(&parent, &path, &entries, cancel)
                    }
                    Self::CompressZip => {
                        jwm_file_core::create_zip(&parent, &path, &entries, cancel)
                    }
                };
                result.map(MutationOutcome::ArchiveOutput).map_err(|error| {
                    if error.kind() == io::ErrorKind::Interrupted {
                        format!("已取消{operation}。")
                    } else {
                        format!("无法{operation}：{error}")
                    }
                })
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
