//! Explicit read-only Notes SSH preview. A modal owns the worker's cancel
//! token and receiver: dismissing/replacing it drops both, never publishing
//! an old result into a later dialog or altering the draft.
use crate::notes_scope::NotebookScope;
use jwm_knowledge::notes_sync::{DesktopPreviewError, PreviewCounts, run_desktop_preview};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};

pub(super) const TITLE: &str = "SSH 笔记同步预览";

pub(super) struct SyncPreview {
    pub session: u64,
    scope: NotebookScope,
    cancelled: Arc<AtomicBool>,
    reply: Option<Receiver<Result<PreviewCounts, DesktopPreviewError>>>,
    message: String,
}

impl SyncPreview {
    pub fn start(
        session: u64,
        scope: NotebookScope,
        home: PathBuf,
        config: PathBuf,
    ) -> Result<Self, String> {
        let (send, reply) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let pinned = scope.clone();
        std::thread::Builder::new()
            .name("notes-ssh-preview".into())
            .spawn(move || {
                let result = pinned
                    .directory()
                    .map_err(|_| DesktopPreviewError::ScopeChanged)
                    .and_then(|directory| {
                        run_desktop_preview(&home, &config, pinned.root(), &directory, &token)
                    });
                let _ = send.send(result);
            })
            .map_err(|_| "无法启动 SSH 预览。".to_owned())?;
        Ok(Self {
            session,
            scope,
            cancelled,
            reply: Some(reply),
            message: "正在比较已选择的配对。仅获取目录摘要，不传输或修改笔记。".into(),
        })
    }

    pub fn pending(&self) -> bool {
        self.reply.is_some()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn button(&self) -> &'static str {
        if self.pending() { "取消" } else { "关闭" }
    }

    pub fn poll(&mut self, current: Option<&NotebookScope>) -> bool {
        let Some(reply) = &self.reply else {
            return false;
        };
        let scope_matches = current.is_some_and(|scope| {
            scope.root() == self.scope.root() && scope.identity() == self.scope.identity()
        });
        if !scope_matches {
            self.cancelled.store(true, Ordering::Release);
            self.reply = None;
            self.message = "笔记本目录已改变，已丢弃同步预览。".into();
            return true;
        }
        let result = match reply.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(DesktopPreviewError::Process),
        };
        self.reply = None;
        self.message = if self.scope.verify().is_err() {
            "笔记本目录已改变，已丢弃同步预览。".into()
        } else {
            match result {
                Ok(n) => format!(
                    "只读预览 · {} 项\n相同 {} · 仅本地 {} · 仅远程 {}\n内容差异 {} · 路径冲突 {}\n未同步、覆盖或删除任何笔记；未保存的草稿不参与比较。",
                    n.total(), n.identical, n.local_only, n.peer_only, n.different, n.path_conflict
                ),
                Err(DesktopPreviewError::ScopeChanged) => "笔记本目录已改变，已丢弃同步预览。".into(),
                Err(DesktopPreviewError::Cancelled) => "预览已取消，未修改笔记。".into(),
                Err(DesktopPreviewError::Deadline) => "SSH 预览超时，未修改笔记。".into(),
                Err(_) => "SSH 预览未完成。请检查配对配置、已安装的同步组件、远程连接或笔记本是否正被同步。未修改笔记。".into(),
            }
        };
        true
    }

    #[cfg(test)]
    pub fn fixture(
        session: u64,
        scope: NotebookScope,
    ) -> (
        Self,
        mpsc::SyncSender<Result<PreviewCounts, DesktopPreviewError>>,
        Arc<AtomicBool>,
    ) {
        let (sender, reply) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self {
                session,
                scope,
                cancelled: cancelled.clone(),
                reply: Some(reply),
                message: "preview pending".into(),
            },
            sender,
            cancelled,
        )
    }
}

impl Drop for SyncPreview {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn real_background_boundary_delivers_complete_summary_to_modal() {
        use std::{
            os::unix::fs::symlink,
            time::{Duration, Instant},
        };
        let root = std::env::temp_dir().join(format!(
            "jwm-sync-worker-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let notebook = root.join("notes");
        let home = root.join("home");
        fs::create_dir_all(&notebook).unwrap();
        let scope = NotebookScope::open(&notebook).unwrap();
        let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        // Real immutable interpreter, synthetic protocol response. The actual
        // installed SSH helper is independently exercised in knowledge tests.
        symlink("/bin/sh", &helper).unwrap();
        let config = root.join("pair.json");
        fs::write(&config, r#"printf '%s
' '{"schema":1,"preview_only":true,"counts":{"identical":1,"local_only":2,"peer_only":3,"different":4,"path_conflict":5}}'"#).unwrap();
        let mut view = SyncPreview::start(1, scope.clone(), home, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while view.pending() {
            assert!(
                Instant::now() < deadline,
                "background preview did not finish"
            );
            view.poll(Some(&scope));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(view.message().contains("只读预览 · 15 项"));
        assert!(view.message().contains("相同 1 · 仅本地 2 · 仅远程 3"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_scope_cancels_and_a_failed_child_never_displays_empty_success() {
        let root = std::env::temp_dir().join(format!(
            "jwm-sync-scope-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let scope = NotebookScope::open(&a).unwrap();
        let other = NotebookScope::open(&b).unwrap();
        let (mut view, sender, token) = SyncPreview::fixture(1, scope.clone());
        assert!(view.poll(Some(&other)));
        assert!(token.load(Ordering::Acquire));
        assert!(sender.send(Ok(PreviewCounts::default())).is_err());
        assert!(view.message().contains("已丢弃"));
        let (mut view, sender, _) = SyncPreview::fixture(2, scope.clone());
        sender.send(Err(DesktopPreviewError::Deadline)).unwrap();
        assert!(view.poll(Some(&scope)));
        assert!(!view.pending());
        assert!(view.message().contains("超时"));
        assert!(!view.message().contains("0 项"));
        let (mut view, sender, _) = SyncPreview::fixture(3, scope.clone());
        sender.send(Ok(PreviewCounts::default())).unwrap();
        fs::rename(&a, root.join("old")).unwrap();
        fs::create_dir(&a).unwrap();
        assert!(view.poll(Some(&scope)));
        assert!(view.message().contains("已丢弃"));
        assert!(!view.message().contains("0 项"));
        fs::remove_dir_all(root).unwrap();
    }
}
