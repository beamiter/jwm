//! Explicit experimental desktop import. The window owns this operation
//! independently from the preview dialog and never interprets a cancellation
//! request as a publication outcome.
use crate::{notes::Notes, notes_scope::NotebookScope};
use gio::prelude::*;
use jwm_content_core::FileVersion;
use jwm_knowledge::notes_sync::{
    DesktopPullCompletion, DesktopPullError, DesktopPullJob, NewNoteError, NewNoteOutcome,
    SelectedDesktopOffer, SelectedPullError,
};
use std::{io, path::PathBuf};

pub(super) const TITLE: &str = "SSH 导入新笔记（实验）";

struct DraftGuard {
    scope: NotebookScope,
    path: Option<PathBuf>,
    version: Option<FileVersion>,
    revision: u64,
}

impl DraftGuard {
    fn capture(notes: &Notes, selection: &SelectedDesktopOffer) -> Result<Self, String> {
        if !notes.sync_import_ready() {
            return Err("请先保存当前草稿，并等待其他笔记操作完成，再重新选择导入。".into());
        }
        let scope = notes.sync_scope().ok_or("没有选定的笔记本。")?;
        if scope.root() != selection.root() {
            return Err("笔记本已改变，请重新预览。".into());
        }
        scope.verify()?;
        Ok(Self {
            scope: scope.clone(),
            path: notes.document.as_ref().and_then(|d| d.file.path()),
            version: notes.open_version(),
            revision: notes.editor.revision,
        })
    }

    fn matches(&self, notes: &Notes, selection: &SelectedDesktopOffer) -> bool {
        notes.sync_import_ready()
            && notes.sync_scope().is_some_and(|scope| {
                scope.root() == self.scope.root()
                    && scope.identity() == self.scope.identity()
                    && scope.root() == selection.root()
            })
            && notes.document.as_ref().and_then(|d| d.file.path()) == self.path
            && notes.open_version() == self.version
            && notes.editor.revision == self.revision
    }
}

pub(super) struct SyncImport {
    pub session: u64,
    guard: DraftGuard,
    job: DesktopPullJob,
    message: String,
    reported: bool,
}

impl SyncImport {
    pub fn start(
        session: u64,
        notes: &Notes,
        selection: SelectedDesktopOffer,
    ) -> Result<Self, String> {
        let guard = DraftGuard::capture(notes, &selection)?;
        let job = DesktopPullJob::start_confirmed(selection)
            .map_err(|_| "无法启动导入，未提交操作。".to_owned())?;
        Ok(Self {
            session,
            guard,
            job,
            message: "正在导入已确认的新笔记。不会覆盖已有文件；请等待结果再关闭窗口。".into(),
            reported: false,
        })
    }

    pub fn pending(&self) -> bool {
        self.job.pending()
    }

    pub fn cancel(&mut self) {
        if self.pending() {
            self.job.cancel();
            self.message = "已请求取消。正在等待确切发布和释放结果，请勿重复导入。".into();
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn poll(&mut self, notes: Option<&mut Notes>) -> bool {
        let eligible = |selection: &SelectedDesktopOffer| {
            if notes
                .as_ref()
                .is_some_and(|notes| self.guard.matches(notes, selection))
            {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        };
        let changed = self.job.poll(eligible);
        if self.reported || self.pending() {
            return changed;
        }
        self.reported = true;
        let completion = self.job.completion().expect("terminal result");
        self.message = describe(completion).into();
        // Even an uncertain publication may have created a new row. Refresh
        // only the original notebook if the saved draft is still unchanged.
        // Never open the imported note or replace the current editor.
        if matches!(
            completion,
            DesktopPullCompletion::Finished(Ok(_))
                | DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
                    SelectedPullError::Import(NewNoteError::PublicationUncertain(_))
                )))
                | DesktopPullCompletion::WorkerLost
        ) && let Some(notes) = notes
            && self.guard.matches(notes, self.job.selected())
        {
            notes.refresh_notebook();
        }
        true
    }
}

fn describe(completion: &DesktopPullCompletion) -> &'static str {
    match completion {
        DesktopPullCompletion::Finished(Ok(result)) => {
            match (result.outcome, result.release.is_ok()) {
                (NewNoteOutcome::Published, true) => "新笔记已导入。原有笔记未被覆盖。",
                (NewNoteOutcome::Published, false) => {
                    "新笔记已导入，但远端释放确认失败。不要重试；请先核对两端状态。"
                }
                (NewNoteOutcome::AlreadyMatching, true) => "目标已存在完全相同的内容。未覆盖文件。",
                (NewNoteOutcome::AlreadyMatching, false) => {
                    "目标内容已匹配，但远端释放确认失败。请先核对，不要重试。"
                }
            }
        }
        DesktopPullCompletion::WorkerLost
        | DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
            SelectedPullError::Import(NewNoteError::PublicationUncertain(_)),
        ))) => "发布结果无法确认。请核对目标笔记；不要自动或盲目重试。",
        DesktopPullCompletion::Finished(Err(
            DesktopPullError::PairChanged
            | DesktopPullError::ScopeChanged
            | DesktopPullError::InvalidPair,
        )) => "配对或目录已改变、无效；未导入，请重新预览。",
        DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
            SelectedPullError::OfferChanged,
        ))) => "远程笔记已改变；未导入，请重新预览。",
        DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
            SelectedPullError::Import(NewNoteError::Conflict),
        ))) => "目标已有不同内容；未覆盖，请处理冲突。",
        DesktopPullCompletion::Finished(Err(_)) => {
            "导入未完成，未发布新笔记。可能已取消、超时、忙碌或连接失败；请重新核对后再操作。"
        }
    }
}

#[cfg(all(test, feature = "experimental-notes-import"))]
mod tests;
