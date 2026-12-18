//! Durable indexing runs alongside the reader and search requests.

use super::{View, index_error, live_index::launch_content_service};
use crate::device_release::{self, TransferGuard};
use gtk4::{gio, glib};
use jwm_content_index::Scan;
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    store::{IndexRefreshJob, Root, SpaceId, Store},
    text_index::{IndexRefreshOutcome, IndexRevision, TextIndex},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

#[derive(Default)]
pub(super) struct RefreshJobs {
    active: RefCell<Option<(SpaceId, Cancellation)>>,
    attempted: Cell<Option<SpaceId>>,
    probing_live: Cell<bool>,
    deferred_live: Cell<bool>,
    epoch: Cell<u64>,
}

impl RefreshJobs {
    pub(super) fn idle(&self) -> bool {
        self.active.borrow().is_none()
    }

    pub(super) fn reset_attempt(&self) {
        self.attempted.set(None);
    }

    fn cancel(&self) {
        if let Some((_, cancel)) = self.active.take() {
            cancel.cancel();
        }
        self.attempted.set(None);
        self.probing_live.set(false);
        self.deferred_live.set(false);
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }
}

impl Drop for RefreshJobs {
    fn drop(&mut self) {
        self.cancel();
    }
}

enum Work {
    Request(Vec<Root>),
    Resume {
        jobs: Vec<IndexRefreshJob>,
        refresh_query: bool,
    },
}

#[derive(Default)]
struct Queued {
    jobs: Vec<IndexRefreshJob>,
    failures: Vec<String>,
}

#[derive(Default)]
struct Receipt {
    completed: usize,
    latest: Option<Scan>,
    external_update: bool,
    revisions: Vec<(Root, IndexRevision)>,
    failure: Option<String>,
}

impl View {
    pub(in crate::knowledge_ui) fn cancel_index_jobs(&self) {
        self.search.index_refreshes.cancel();
    }

    pub(super) fn notify_live_index_reconcile(self: &Rc<Self>, space: SpaceId) {
        if self.current().and_then(|state| state.space) != Some(space) {
            return;
        }
        let queue = &self.search.index_refreshes;
        if queue.probing_live.get() || !queue.idle() {
            queue.deferred_live.set(true);
            return;
        }
        queue.probing_live.set(true);
        let epoch = queue.epoch.get();
        let view = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let pending = gio::spawn_blocking(move || {
                Store::from_environment()?.pending_index_refreshes(space)
            })
            .await;
            let Some(view) = view.upgrade() else { return };
            let queue = &view.search.index_refreshes;
            if queue.epoch.get() != epoch {
                return;
            }
            queue.probing_live.set(false);
            if view.current().and_then(|state| state.space) != Some(space) {
                return;
            }
            if let Ok(Ok(jobs)) = pending {
                queue.attempted.set(None);
                view.resume_pending(Some(space), jobs, false);
            }
            if queue.idle() && queue.deferred_live.replace(false) {
                view.notify_live_index_reconcile(space);
            }
        });
    }

    pub(in crate::knowledge_ui) fn resume_index_jobs(
        self: &Rc<Self>,
        space: Option<SpaceId>,
        pending: Vec<IndexRefreshJob>,
    ) {
        self.resume_pending(space, pending, true);
    }

    fn resume_pending(
        self: &Rc<Self>,
        space: Option<SpaceId>,
        pending: Vec<IndexRefreshJob>,
        refresh_query: bool,
    ) {
        let queue = &self.search.index_refreshes;
        if queue
            .active
            .borrow()
            .as_ref()
            .is_some_and(|(active, _)| Some(*active) != space)
        {
            queue.cancel();
        }
        let Some(space) = space else { return };
        if !queue.idle() || queue.attempted.get() == Some(space) || pending.is_empty() {
            return;
        }
        queue.attempted.set(Some(space));
        let mut holds = Vec::new();
        let mut ready = Vec::new();
        for job in pending {
            if let Ok(guard) = device_release::hold_transfer(&[&job.root().path]) {
                ready.push(job);
                holds.push(guard);
            }
        }
        if ready.is_empty() {
            self.search
                .index_status
                .set_text("等待来源恢复后可继续索引。");
            return;
        }
        self.search.index_status.set_text("正在继续未完成的索引…");
        self.start_index_jobs(
            space,
            Work::Resume {
                jobs: ready,
                refresh_query,
            },
            holds,
        );
    }

    pub(in crate::knowledge_ui) fn rebuild_search_index(self: &Rc<Self>) {
        if !self.search.index_refreshes.idle() || self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else { return };
        let Some(space) = state.space else { return };
        let roots: Vec<_> = self
            .catalog
            .borrow()
            .roots
            .iter()
            .filter(|root| state.root.as_ref().is_none_or(|path| &root.path == path))
            .cloned()
            .collect();
        if roots.is_empty() {
            return;
        }
        let mut holds = Vec::new();
        let mut ready = Vec::new();
        let mut skipped = 0;
        for root in roots {
            if let Some(hold) = self.hold(&root.path) {
                holds.push(hold);
                ready.push(root);
            } else {
                skipped += 1;
            }
        }
        if skipped != 0 {
            self.status.set_text(&format!(
                "{skipped} 个来源正在释放设备，恢复后可再次更新索引。"
            ));
        }
        if ready.is_empty() {
            return;
        }
        self.search.index_status.set_text("正在更新来源索引…");
        self.start_index_jobs(space, Work::Request(ready), holds);
    }

    fn start_index_jobs(self: &Rc<Self>, space: SpaceId, work: Work, holds: Vec<TransferGuard>) {
        let queue = &self.search.index_refreshes;
        let cancel = Cancellation::default();
        let epoch = queue.epoch.get();
        let refresh_query = !matches!(
            &work,
            Work::Resume {
                refresh_query: false,
                ..
            }
        );
        queue.active.replace(Some((space, cancel.clone())));
        self.sync_controls();
        let view = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _holds = holds;
            let queued = match work {
                Work::Request(roots) => {
                    let cancel = cancel.clone();
                    gio::spawn_blocking(move || queue_request(space, &roots, &cancel)).await
                }
                Work::Resume { jobs, .. } => Ok(Ok(Queued {
                    jobs,
                    ..Queued::default()
                })),
            };
            let result = match queued {
                Ok(Ok(queued)) => {
                    if !queued.jobs.is_empty() {
                        launch_content_service();
                    }
                    gio::spawn_blocking(move || {
                        let mut receipt = run(space, queued.jobs, &cancel)?;
                        if !queued.failures.is_empty() {
                            let failures = queued.failures.join(" ");
                            match &mut receipt.failure {
                                Some(failure) => {
                                    failure.push(' ');
                                    failure.push_str(&failures);
                                }
                                None => receipt.failure = Some(failures),
                            }
                        }
                        Ok(receipt)
                    })
                    .await
                }
                Ok(Err(message)) => Ok(Err(message)),
                Err(error) => Err(error),
            };
            let Some(view) = view.upgrade() else { return };
            let queue = &view.search.index_refreshes;
            if queue.epoch.get() != epoch {
                return;
            }
            queue.active.take();
            view.sync_controls();
            if view.current().and_then(|state| state.space) != Some(space) {
                return;
            }
            match result {
                Ok(Ok(receipt)) => view.show_index_receipt(space, receipt, refresh_query),
                Ok(Err(message)) => view.search.index_status.set_text(&message),
                Err(_) => view
                    .search
                    .index_status
                    .set_text("索引任务已保留，可重新打开知识库继续。"),
            }
            if queue.deferred_live.replace(false) {
                view.notify_live_index_reconcile(space);
            }
        });
    }

    fn show_index_receipt(self: &Rc<Self>, space: SpaceId, receipt: Receipt, refresh_query: bool) {
        let updated = receipt.completed != 0 || receipt.external_update;
        let mut status = match receipt.latest {
            Some(scan) if receipt.completed == 1 => scan_status(&scan),
            Some(_) => format!("已完成 {} 个来源的索引更新。", receipt.completed),
            None if receipt.external_update => "索引已更新，当前请求已离开队列。".into(),
            None if receipt.failure.is_none() => "本次索引请求已不在队列中。".into(),
            None => String::new(),
        };
        if let Some(error) = receipt.failure {
            if !status.is_empty() {
                status.push(' ');
            }
            status.push_str(&format!("索引待重试。{error}"));
        }
        self.search.index_status.set_text(&status);
        if updated {
            let mut catalog = self.catalog.borrow_mut();
            let still_pending =
                |path: &PathBuf| !receipt.revisions.iter().any(|(root, _)| &root.path == path);
            catalog.unindexed_roots.retain(still_pending);
            catalog.unavailable_roots.retain(still_pending);
            drop(catalog);
            self.render_setup_hint();
            self.reprobe_live_index(space);
        }
        if !updated || self.pending.borrow().is_some() {
            return;
        }
        if !refresh_query {
            let session = self.search.session.borrow().clone();
            if let Some(session) = session {
                self.expire_search_page(&session);
            }
        } else if let Some(state) = self
            .update(|state| state.query.session = None)
            .filter(|state| state.query.submitted)
        {
            self.observe_refresh_publications(space, receipt.revisions);
            self.search_documents(state);
        }
    }
}

fn queue_request(space: SpaceId, roots: &[Root], cancel: &Cancellation) -> Result<Queued, String> {
    cancel.check().map_err(|error| error.to_string())?;
    let store = Store::from_environment().map_err(|error| error.to_string())?;
    let mut queued = Queued::default();
    for root in roots {
        cancel.check().map_err(|error| error.to_string())?;
        match store.request_index_refresh(space, root) {
            Ok(job) => queued.jobs.push(job),
            Err(error) => queued
                .failures
                .push(format!("{}：{error}", root.path.display())),
        }
    }
    Ok(queued)
}

fn run(
    space: SpaceId,
    jobs: Vec<IndexRefreshJob>,
    cancel: &Cancellation,
) -> Result<Receipt, String> {
    let store = Store::from_environment().map_err(|error| error.to_string())?;
    let index = TextIndex::from_environment().map_err(index_error)?;
    let mut receipt = Receipt::default();
    for job in jobs {
        let prior = index.index_revision(&store, space, job.root()).ok();
        loop {
            cancel.check().map_err(|error| error.to_string())?;
            match index.run_index_refresh(&store, &job, cancel) {
                Ok(IndexRefreshOutcome::Waiting) => std::thread::sleep(Duration::from_millis(150)),
                Ok(IndexRefreshOutcome::Indexed(scan)) => {
                    receipt.completed += 1;
                    receipt.latest = Some(scan);
                    if let Ok(Some(revision)) = index.index_revision(&store, space, job.root()) {
                        receipt.revisions.push((job.root().clone(), revision));
                    }
                    break;
                }
                Ok(IndexRefreshOutcome::Superseded) => {
                    if let Some(prior) = &prior
                        && let Ok(Some(revision)) = index.index_revision(&store, space, job.root())
                        && prior.as_ref() != Some(&revision)
                    {
                        receipt.external_update = true;
                        receipt.revisions.push((job.root().clone(), revision));
                    }
                    break;
                }
                Err(error) => {
                    receipt.failure.get_or_insert_with(|| index_error(error));
                    break;
                }
            }
        }
    }
    Ok(receipt)
}

fn scan_status(scan: &Scan) -> String {
    let mut status = format!(
        "已索引 {} 项，复用 {} 项，跳过 {} 项。",
        scan.indexed, scan.reused, scan.skipped
    );
    if scan.pdf_text_pages != 0
        || scan.pdf_unavailable != 0
        || scan.pdf_partial != 0
        || scan.pdf_no_text != 0
    {
        status.push_str(&format!(
            " PDF 有文本 {} 页，{} 份仅部分覆盖，{} 份无正文，{} 份未能提取。",
            scan.pdf_text_pages, scan.pdf_partial, scan.pdf_no_text, scan.pdf_unavailable
        ));
    }
    status
}
