//! Explicit read-only Notes SSH preview. A modal owns the worker's cancel
//! token and receiver: dismissing/replacing it drops both, never publishing
//! an old result into a later dialog or altering the draft.
use crate::notes_scope::NotebookScope;
use jwm_knowledge::notes_sync::{
    BoundPreviewOffers, DesktopPreviewError, PreviewCounts, run_desktop_bound_offers,
    run_desktop_preview,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};

pub(super) const TITLE: &str = "SSH 笔记同步预览";
pub(super) const OFFERS_TITLE: &str = "SSH 远程笔记导入预览";
const PAGE_SIZE: usize = 4;

pub(super) enum PreviewReceipt {
    Summary(PreviewCounts),
    Offers(BoundPreviewOffers),
}
impl From<PreviewCounts> for PreviewReceipt {
    fn from(counts: PreviewCounts) -> Self {
        Self::Summary(counts)
    }
}

pub(super) struct SyncPreview {
    pub session: u64,
    scope: NotebookScope,
    cancelled: Arc<AtomicBool>,
    reply: Option<Receiver<Result<PreviewReceipt, DesktopPreviewError>>>,
    offers_mode: bool,
    offers: Option<BoundPreviewOffers>,
    page: usize,
    message: String,
}

impl SyncPreview {
    pub fn start(
        session: u64,
        scope: NotebookScope,
        home: PathBuf,
        config: PathBuf,
    ) -> Result<Self, String> {
        Self::start_mode(session, scope, home, config, false)
    }

    pub fn start_offers(
        session: u64,
        scope: NotebookScope,
        home: PathBuf,
        config: PathBuf,
    ) -> Result<Self, String> {
        Self::start_mode(session, scope, home, config, true)
    }

    fn start_mode(
        session: u64,
        scope: NotebookScope,
        home: PathBuf,
        config: PathBuf,
        offers_mode: bool,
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
                        if offers_mode {
                            run_desktop_bound_offers(
                                &home,
                                &config,
                                pinned.root(),
                                &directory,
                                &token,
                            )
                            .map(PreviewReceipt::Offers)
                        } else {
                            run_desktop_preview(&home, &config, pinned.root(), &directory, &token)
                                .map(PreviewReceipt::Summary)
                        }
                    });
                let _ = send.send(result);
            })
            .map_err(|_| "无法启动 SSH 预览。".to_owned())?;
        Ok(Self {
            session,
            scope,
            cancelled,
            reply: Some(reply),
            offers_mode,
            offers: None,
            page: 0,
            message: if offers_mode {
                "正在比较可信配对。仅获取可导入的新笔记路径和版本，不传输正文或修改笔记。"
            } else {
                "正在比较已选择的配对。仅获取目录摘要，不传输或修改笔记。"
            }
            .into(),
        })
    }

    pub fn title(&self) -> &'static str {
        if self.offers_mode {
            OFFERS_TITLE
        } else {
            TITLE
        }
    }

    pub fn has_offers_receipt(&self) -> bool {
        self.offers.is_some()
    }

    pub fn offers_mode(&self) -> bool {
        self.offers_mode
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn can_page(&self, next: bool) -> bool {
        self.offers.as_ref().is_some_and(|bound| {
            if next {
                (self.page + 1) * PAGE_SIZE < bound.preview().offers.len()
            } else {
                self.page > 0
            }
        })
    }

    pub fn turn_page(&mut self, expected: usize, next: bool) {
        if self.page == expected && self.can_page(next) {
            if next {
                self.page += 1;
            } else {
                self.page -= 1;
            }
            self.message = self.offer_message();
        }
    }

    fn offer_message(&self) -> String {
        let Some(bound) = &self.offers else {
            return String::new();
        };
        let preview = bound.preview();
        let n = &preview.counts;
        let mut text = format!(
            "只读预览 · {} 项
相同 {} · 仅本地 {} · 仅远程 {}
内容差异 {} · 路径冲突 {}
顶层新笔记 {} 项，可查看 {} 项，省略 {} 项。",
            n.total(),
            n.identical,
            n.local_only,
            n.peer_only,
            n.different,
            n.path_conflict,
            preview.offers_total,
            preview.offers.len(),
            preview.offers_omitted,
        );
        if preview.offers.is_empty() {
            text.push_str(if n.peer_only > 0 {
                "
存在仅远程项目，但没有可导入的顶层新笔记。"
            } else {
                "
没有可导入的顶层新笔记。"
            });
        } else {
            text.push_str(&format!(
                "
第 {} / {} 页",
                self.page + 1,
                preview.offers.len().div_ceil(PAGE_SIZE)
            ));
            for offer in preview
                .offers
                .iter()
                .skip(self.page * PAGE_SIZE)
                .take(PAGE_SIZE)
            {
                // Always keep the actual path/digest in the receipt. This
                // display-only preview bounds long labels and escapes bidi.
                let mut name: String = offer.path.chars().take(56).flat_map(|c| {
                    if matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') || c.is_control() {
                        c.escape_unicode().to_string().chars().collect::<Vec<_>>()
                    } else { vec![c] }
                }).collect();
                if offer.path.chars().count() > 56 {
                    name.push('…');
                }
                let digest: String = offer.offered.digest[..4]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                text.push_str(&format!(
                    "
• {} · {} B · {}",
                    name, offer.offered.bytes, digest
                ));
            }
        }
        text.push_str(
            "
仅显示快照，尚未导入、覆盖或删除；未保存的草稿不参与比较。",
        );
        text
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
        if self.reply.is_none() && self.offers.is_none() {
            return false;
        }
        let scope_matches = current.is_some_and(|scope| {
            scope.root() == self.scope.root() && scope.identity() == self.scope.identity()
        });
        if !scope_matches {
            self.cancelled.store(true, Ordering::Release);
            self.reply = None;
            self.offers = None;
            self.message = "笔记本目录已改变，已丢弃同步预览。".into();
            return true;
        }
        let Some(reply) = &self.reply else {
            return false;
        };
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
                Ok(PreviewReceipt::Summary(n)) => format!(
                    "只读预览 · {} 项\n相同 {} · 仅本地 {} · 仅远程 {}\n内容差异 {} · 路径冲突 {}\n未同步、覆盖或删除任何笔记；未保存的草稿不参与比较。",
                    n.total(), n.identical, n.local_only, n.peer_only, n.different, n.path_conflict
                ),
                Ok(PreviewReceipt::Offers(bound)) => {
                    self.offers = Some(bound);
                    self.offer_message()
                }
                Err(DesktopPreviewError::PairChanged) => "配对配置已改变或无效，请重新选择并预览。未修改笔记。".into(),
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
        mpsc::SyncSender<Result<PreviewReceipt, DesktopPreviewError>>,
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
                offers_mode: false,
                offers: None,
                page: 0,
                message: "preview pending".into(),
            },
            sender,
            cancelled,
        )
    }
}

#[cfg(test)]
pub(super) fn fixture_offers(
    root: &std::path::Path,
    scope: NotebookScope,
    n: usize,
    peer_only: usize,
) -> SyncPreview {
    use std::{
        fs,
        os::unix::fs::symlink,
        time::{Duration, Instant},
    };
    let home = root.join("home");
    let config = root.join("pair.json");
    let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-preview");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    if !helper.exists() {
        symlink("/bin/sh", &helper).unwrap();
    }
    let rows: Vec<_> = (0..n.min(128))
        .map(|i| {
            serde_json::json!({
                "path": format!("{i:04} 研究.md"), "bytes": i, "sha256": "ab".repeat(32)
            })
        })
        .collect();
    let receipt = serde_json::json!({
        "schema":1, "preview_only":true,
        "counts":{"identical":0,"local_only":0,"peer_only":peer_only,"different":0,"path_conflict":0},
        "offers_total":n,"offers_omitted":n-rows.len(),"offers":rows
    });
    fs::write(&config, format!("printf '%s\\n' '{receipt}'")).unwrap();
    let mut view = SyncPreview::start_offers(41, scope.clone(), home, config).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while view.pending() {
        assert!(Instant::now() < deadline);
        view.poll(Some(&scope));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(view.offers.is_some(), "{}", view.message());
    view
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
    fn bound_offer_pages_are_bounded_and_nested_only_is_not_empty_success() {
        let root = std::env::temp_dir().join(format!(
            "jwm-offer-ui-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let notebook = root.join("notes");
        fs::create_dir_all(&notebook).unwrap();
        let scope = NotebookScope::open(&notebook).unwrap();
        let mut view = fixture_offers(&root, scope.clone(), 129, 130);
        assert!(
            view.message()
                .contains("顶层新笔记 129 项，可查看 128 项，省略 1 项")
        );
        assert!(view.message().contains("0000 研究.md"));
        assert!(!view.message().contains("0004 研究.md"));
        view.turn_page(0, true);
        assert!(view.message().contains("0004 研究.md"));
        view.turn_page(0, true);
        assert_eq!(view.page(), 1);
        while view.can_page(true) {
            view.turn_page(view.page(), true);
        }
        assert_eq!(view.page(), 31);
        assert!(view.message().contains("0127 研究.md"));
        assert!(!view.message().contains("0128 研究.md"));
        assert!(view.poll(None));
        assert!(!view.can_page(false));
        assert!(view.message().contains("已丢弃"));
        let empty = fixture_offers(&root, scope, 0, 1);
        assert!(!empty.can_page(true));
        assert!(
            empty
                .message()
                .contains("存在仅远程项目，但没有可导入的顶层新笔记")
        );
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
        assert!(sender.send(Ok(PreviewCounts::default().into())).is_err());
        assert!(view.message().contains("已丢弃"));
        let (mut view, sender, _) = SyncPreview::fixture(2, scope.clone());
        sender.send(Err(DesktopPreviewError::Deadline)).unwrap();
        assert!(view.poll(Some(&scope)));
        assert!(!view.pending());
        assert!(view.message().contains("超时"));
        assert!(!view.message().contains("0 项"));
        let (mut view, sender, _) = SyncPreview::fixture(3, scope.clone());
        sender.send(Ok(PreviewCounts::default().into())).unwrap();
        fs::rename(&a, root.join("old")).unwrap();
        fs::create_dir(&a).unwrap();
        assert!(view.poll(Some(&scope)));
        assert!(view.message().contains("已丢弃"));
        assert!(!view.message().contains("0 项"));
        fs::remove_dir_all(root).unwrap();
    }
}
