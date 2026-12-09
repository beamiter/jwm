//! Window-local transfers retain their source and destination observations.
use crate::{
    MutationOutcome, MutationWork, Shared, SignalOnDrop, batch_copy_result, copy_ui,
    transfer_progress::{Progress, Transfer},
};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{Cancellation, DirectoryHandle};
use std::{
    cell::Cell,
    collections::VecDeque,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

const PENDING_LIMIT: usize = 8;
const RECENT_LIMIT: usize = 8;

type Run = Box<dyn FnOnce(&Cancellation, &Progress) -> Result<MutationOutcome, String> + Send>;

pub(super) struct Job {
    pub(super) parent: Arc<DirectoryHandle>,
    pub(super) path: PathBuf,
    pub(super) operation: &'static str,
    pub(super) detail: String,
    pub(super) initial_status: String,
    pub(super) run: Run,
}

enum Pending {
    Ready(Job),
    Preparing(Cancellation),
}

struct Entry {
    id: u64,
    detail: String,
    pending: Pending,
}

struct Recent {
    message: String,
    report: Option<Rc<batch_copy_result::BatchCopyReport>>,
}

#[derive(Default)]
pub(super) struct Queue {
    pending: VecDeque<Entry>,
    active: Option<(&'static str, String)>,
    recent: VecDeque<Recent>,
    next: u64,
    revision: u64,
    captures: Arc<AtomicUsize>,
    closed: bool,
}

impl Queue {
    pub(super) fn queued_count(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn has_work(&self) -> bool {
        self.active.is_some() || self.has_pending() || self.captures.load(Ordering::Acquire) != 0
    }

    fn insert(&mut self, detail: String, pending: Pending) -> Option<u64> {
        if self.closed || self.pending.len() >= PENDING_LIMIT {
            return None;
        }
        self.next = self.next.checked_add(1)?;
        let id = self.next;
        self.pending.push_back(Entry {
            id,
            detail,
            pending,
        });
        self.revision = self.revision.wrapping_add(1);
        Some(id)
    }

    fn record(&mut self, message: String, report: Option<Rc<batch_copy_result::BatchCopyReport>>) {
        self.recent.push_front(Recent { message, report });
        self.recent.truncate(RECENT_LIMIT);
        self.revision = self.revision.wrapping_add(1);
    }

    fn take_ready(&mut self) -> Option<Job> {
        if !matches!(
            self.pending.front().map(|entry| &entry.pending),
            Some(Pending::Ready(_))
        ) {
            return None;
        }
        let entry = self.pending.pop_front()?;
        self.revision = self.revision.wrapping_add(1);
        match entry.pending {
            Pending::Ready(job) => Some(job),
            Pending::Preparing(_) => unreachable!("only a ready FIFO head is taken"),
        }
    }

    pub(super) fn finish(
        &mut self,
        message: String,
        report: Option<Rc<batch_copy_result::BatchCopyReport>>,
    ) {
        if let Some((_, detail)) = self.active.take() {
            let result = if message.contains(&detail) {
                message
            } else {
                format!("{message}\n{detail}")
            };
            self.record(result, report);
        }
    }

    fn remove(&mut self, id: u64) -> bool {
        let Some(index) = self.pending.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let entry = self.pending.remove(index).expect("the queued entry exists");
        if let Pending::Preparing(cancel) = entry.pending {
            cancel.cancel();
        }
        self.record(format!("已从队列移除，未开始：{}", entry.detail), None);
        true
    }

    fn clear_pending(&mut self) {
        while let Some(entry) = self.pending.pop_front() {
            if let Pending::Preparing(cancel) = entry.pending {
                cancel.cancel();
            }
            self.record(format!("已从队列移除，未开始：{}", entry.detail), None);
        }
    }

    pub(super) fn close(&mut self) {
        self.closed = true;
        self.clear_pending();
    }
}

/// A preflight worker holds this slot until it actually exits, even when its
/// visible placeholder has already been removed from the queue.
pub(super) struct CaptureSlot(Arc<AtomicUsize>);

impl Drop for CaptureSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct Reservation {
    state: Weak<std::cell::RefCell<crate::Browser>>,
    status: glib::WeakRef<gtk::Label>,
    id: Option<u64>,
    cancel: Cancellation,
}

impl Reservation {
    pub(super) fn cancel(&self) -> Cancellation {
        self.cancel.clone()
    }

    /// Complete the original FIFO placeholder with already observed sources.
    /// A late result for a removed or closed queue cannot dispatch anything.
    pub(super) fn complete(mut self, result: Result<Job, String>) -> bool {
        let Some(id) = self.id.take() else {
            return false;
        };
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let wake;
        let accepted;
        let mut failure = None;
        {
            let mut browser = state.borrow_mut();
            let queue = &mut browser.transfer_queue;
            if queue.closed || self.cancel.check().is_err() {
                return false;
            }
            let Some(index) = queue.pending.iter().position(|entry| entry.id == id) else {
                return false;
            };
            match result {
                Ok(job) => {
                    queue.pending[index].detail = job.detail.clone();
                    queue.pending[index].pending = Pending::Ready(job);
                    queue.revision = queue.revision.wrapping_add(1);
                    accepted = true;
                }
                Err(error) => {
                    let entry = queue.pending.remove(index).expect("the reservation exists");
                    let message = format!("未加入传输：{error}\n{}", entry.detail);
                    queue.record(message.clone(), None);
                    failure = Some(message);
                    accepted = false;
                }
            }
            wake = browser.wake.clone();
        }
        if let Some(message) = failure
            && let Some(status) = self.status.upgrade()
        {
            copy_ui::notice(&status, &message);
        }
        wake.signal();
        accepted
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(id) = self.id.take()
            && let Some(state) = self.state.upgrade()
        {
            let wake = {
                let mut browser = state.borrow_mut();
                browser.transfer_queue.remove(id);
                browser.wake.clone()
            };
            wake.signal();
        }
    }
}

pub(super) fn reserve(
    state: &Shared,
    status: &gtk::Label,
    detail: String,
) -> Option<(Reservation, CaptureSlot)> {
    if state.borrow().dialog_open {
        copy_ui::notice(status, "请先关闭当前文件操作对话框。");
        return None;
    }
    let inserted = {
        let mut browser = state.borrow_mut();
        let queue = &mut browser.transfer_queue;
        if queue.captures.load(Ordering::Acquire) >= PENDING_LIMIT {
            None
        } else {
            let cancel = Cancellation::default();
            queue
                .insert(detail.clone(), Pending::Preparing(cancel.clone()))
                .map(|id| {
                    queue.captures.fetch_add(1, Ordering::AcqRel);
                    (id, cancel, CaptureSlot(queue.captures.clone()))
                })
        }
    };
    let Some((id, cancel, slot)) = inserted else {
        copy_ui::notice(status, "传输队列已满，请等待任务完成或减少等待项目。");
        return None;
    };
    state.borrow().wake.signal();
    copy_ui::notice(status, &format!("正在核对待传输项目：{detail}"));
    Some((
        Reservation {
            state: Rc::downgrade(state),
            status: status.downgrade(),
            id: Some(id),
            cancel,
        },
        slot,
    ))
}

pub(super) fn submit(state: &Shared, status: &gtk::Label, job: Job) -> bool {
    if state.borrow().dialog_open {
        copy_ui::notice(status, "请先关闭当前文件操作对话框。");
        return false;
    }
    let detail = job.detail.clone();
    let accepted = {
        let mut browser = state.borrow_mut();
        browser
            .transfer_queue
            .insert(detail.clone(), Pending::Ready(job))
            .is_some()
    };
    if !accepted {
        copy_ui::notice(status, "传输队列已满，请等待任务完成或减少等待项目。");
        return false;
    }
    copy_ui::notice(status, &format!("已加入传输队列：{detail}"));
    start_next(state, status);
    state.borrow().wake.signal();
    true
}

pub(super) fn start_next(state: &Shared, status: &gtk::Label) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some() || browser.dialog_open || browser.transfer_queue.closed {
        return;
    }
    let Some(job) = browser.transfer_queue.take_ready() else {
        return;
    };
    let Job {
        parent,
        path,
        operation,
        detail,
        initial_status,
        run,
    } = job;
    let wake = browser.wake.clone();
    let transfer = Transfer::new(wake.clone(), detail.clone());
    let (cancel, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let (send, reply) = mpsc::sync_channel(1);
    let result = thread::Builder::new()
        .name("jwm-files-transfer".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let _ = send.send(run(&cancel, &progress));
        });
    let message = match result {
        Ok(_) => {
            browser.transfer_queue.active = Some((operation, detail));
            browser.mutation = Some(MutationWork {
                directory_identity: parent.identity(),
                path,
                operation,
                reply,
                copy: Some(transfer),
            });
            initial_status
        }
        Err(error) => {
            let message = format!("无法启动{operation}：{error}");
            browser
                .transfer_queue
                .record(format!("{message}\n{detail}"), None);
            browser.wake.signal();
            message
        }
    };
    drop(browser);
    copy_ui::notice(status, &message);
}

pub(super) struct Panel {
    button: gtk::MenuButton,
    rows: gtk::Box,
    state: Weak<std::cell::RefCell<crate::Browser>>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    popover: glib::WeakRef<gtk::Popover>,
    open: batch_copy_result::OpenDestination,
    revision: Cell<Option<u64>>,
}

impl Panel {
    pub(super) fn new(
        layout: &gtk::Box,
        state: &Shared,
        window: &gtk::ApplicationWindow,
        open: batch_copy_result::OpenDestination,
    ) -> Self {
        let button = gtk::MenuButton::new();
        button.set_label("传输队列");
        button.set_widget_name("jwm-files-transfer-queue");
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 6);
        rows.set_focusable(true);
        rows.set_margin_start(8);
        rows.set_margin_end(8);
        rows.set_margin_top(8);
        rows.set_margin_bottom(8);
        let scroll = gtk::ScrolledWindow::builder()
            .min_content_width(420)
            .max_content_height(320)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&rows)
            .build();
        let popover = gtk::Popover::new();
        popover.set_child(Some(&scroll));
        button.set_popover(Some(&popover));
        button.set_visible(false);
        layout.append(&button);
        Self {
            button,
            rows,
            state: Rc::downgrade(state),
            window: window.downgrade(),
            open,
            popover: popover.downgrade(),
            revision: Cell::new(None),
        }
    }

    pub(super) fn update(&self, queue: &Queue) {
        if self.revision.replace(Some(queue.revision)) == Some(queue.revision) {
            return;
        }
        self.button.set_visible(
            queue.active.is_some() || !queue.pending.is_empty() || !queue.recent.is_empty(),
        );
        self.button.set_label(&if queue.pending.is_empty() {
            if queue.active.is_some() {
                "正在传输".into()
            } else {
                "传输记录".into()
            }
        } else {
            format!("等待中的传输（{}）", queue.pending.len())
        });
        // Keep popover focus alive while Preparing rows become Ready and the
        // old row widgets are replaced during the next layout pass.
        if self
            .rows
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| {
                focus != *self.rows.upcast_ref::<gtk::Widget>() && focus.is_ancestor(&self.rows)
            })
        {
            self.rows.grab_focus();
        }
        while let Some(row) = self.rows.first_child() {
            self.rows.remove(&row);
        }
        if let Some((operation, detail)) = &queue.active {
            let label = gtk::Label::new(Some(&format!("正在{operation}：{detail}")));
            label.set_widget_name("jwm-files-transfer-active-detail");
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_selectable(true);
            self.rows.append(&label);
        }
        for entry in &queue.pending {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let operation = match &entry.pending {
                Pending::Ready(job) => job.operation,
                Pending::Preparing(_) => "正在核对",
            };
            row.set_widget_name(if matches!(&entry.pending, Pending::Preparing(_)) {
                "jwm-files-transfer-preparing"
            } else {
                "jwm-files-transfer-ready"
            });
            let detail = gtk::Label::new(Some(&format!("{operation} · {}", entry.detail)));
            detail.set_widget_name("jwm-files-transfer-queued-detail");
            detail.set_xalign(0.0);
            detail.set_hexpand(true);
            detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            detail.set_tooltip_text(Some(&entry.detail));
            row.append(&detail);
            let remove = gtk::Button::with_label("移除");
            remove.set_widget_name("jwm-files-transfer-remove");
            let (state, id) = (self.state.clone(), entry.id);
            remove.connect_clicked(move |_| {
                if let Some(state) = state.upgrade() {
                    let wake = {
                        let mut browser = state.borrow_mut();
                        browser.transfer_queue.remove(id);
                        browser.wake.clone()
                    };
                    wake.signal();
                }
            });
            row.append(&remove);
            self.rows.append(&row);
        }
        if !queue.pending.is_empty() {
            let clear = gtk::Button::with_label("清空等待项目");
            clear.set_widget_name("jwm-files-transfer-clear");
            clear.set_halign(gtk::Align::End);
            let state = self.state.clone();
            clear.connect_clicked(move |_| {
                if let Some(state) = state.upgrade() {
                    let wake = {
                        let mut browser = state.borrow_mut();
                        browser.transfer_queue.clear_pending();
                        browser.wake.clone()
                    };
                    wake.signal();
                }
            });
            self.rows.append(&clear);
        }
        for recent in &queue.recent {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let label = gtk::Label::new(Some(&recent.message));
            label.set_widget_name("jwm-files-transfer-recent-result");
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_max_width_chars(48);
            label.set_selectable(true);
            label.set_hexpand(true);
            row.append(&label);
            if let Some(report) = &recent.report {
                let button = gtk::Button::with_label("查看明细");
                button.set_widget_name("jwm-files-transfer-recent-report");
                button.set_valign(gtk::Align::Start);
                let (window, popover, report, open) = (
                    self.window.clone(),
                    self.popover.clone(),
                    report.clone(),
                    self.open.clone(),
                );
                button.connect_clicked(move |_| {
                    if let Some(popover) = popover.upgrade() {
                        popover.popdown();
                    }
                    if let Some(window) = window.upgrade() {
                        batch_copy_result::show(&window, &report, &open);
                    }
                });
                row.append(&button);
            }
            self.rows.append(&row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_reservations_and_removed_capture_slots_stay_bounded() {
        let mut queue = Queue::default();
        let first = queue
            .insert("first".into(), Pending::Preparing(Cancellation::default()))
            .unwrap();
        let second = queue
            .insert("second".into(), Pending::Preparing(Cancellation::default()))
            .unwrap();
        assert_eq!(queue.pending.front().unwrap().id, first);
        assert!(queue.remove(first));
        assert_eq!(queue.pending.front().unwrap().id, second);
        assert!(!queue.remove(first));
        for _ in 1..PENDING_LIMIT {
            assert!(
                queue
                    .insert(
                        "pending".into(),
                        Pending::Preparing(Cancellation::default())
                    )
                    .is_some()
            );
        }
        assert!(
            queue
                .insert(
                    "overflow".into(),
                    Pending::Preparing(Cancellation::default())
                )
                .is_none()
        );

        queue.captures.store(PENDING_LIMIT, Ordering::Release);
        let slot = CaptureSlot(queue.captures.clone());
        queue.clear_pending();
        assert_eq!(queue.captures.load(Ordering::Acquire), PENDING_LIMIT);
        drop(slot);
        assert_eq!(queue.captures.load(Ordering::Acquire), PENDING_LIMIT - 1);
        queue.close();
        assert!(
            queue
                .insert("closed".into(), Pending::Preparing(Cancellation::default()))
                .is_none()
        );
        assert_eq!(queue.recent.len(), RECENT_LIMIT);
    }

    #[test]
    fn a_ready_job_cannot_overtake_earlier_source_capture() {
        let mut queue = Queue::default();
        let capture = queue
            .insert(
                "capture".into(),
                Pending::Preparing(Cancellation::default()),
            )
            .unwrap();
        let path = std::env::temp_dir();
        let parent = Arc::new(DirectoryHandle::open(&path).unwrap());
        let ready = Job {
            parent,
            path,
            operation: "复制",
            detail: "ready".into(),
            initial_status: "ready".into(),
            run: Box::new(|_, _| panic!("a queued job must not run in the model test")),
        };
        queue
            .insert(ready.detail.clone(), Pending::Ready(ready))
            .unwrap();
        assert!(queue.take_ready().is_none());
        assert!(queue.remove(capture));
        assert_eq!(queue.take_ready().unwrap().detail, "ready");
        assert!(queue.take_ready().is_none());
    }

    #[test]
    fn recent_batch_details_keep_their_original_report_and_expire_with_the_bounded_history() {
        let report = |name: &str| {
            Rc::new(batch_copy_result::BatchCopyReport::from_operations(
                std::path::Path::new("/fixture/destination"),
                "复制",
                [(name.into(), batch_copy_result::BatchStatus::Published)],
            ))
        };
        let first = report("first native item");
        let second = report("second native item");
        let first_weak = Rc::downgrade(&first);
        let second_weak = Rc::downgrade(&second);
        let mut queue = Queue {
            active: Some(("复制", "first batch".into())),
            ..Default::default()
        };
        queue.finish("first completed".into(), Some(first.clone()));
        queue.active = Some(("复制", "second batch".into()));
        queue.finish("second completed".into(), Some(second.clone()));
        assert!(Rc::ptr_eq(
            queue.recent[0].report.as_ref().unwrap(),
            &second
        ));
        assert!(Rc::ptr_eq(queue.recent[1].report.as_ref().unwrap(), &first));
        assert!(queue.recent[0].message.contains("second batch"));
        assert!(queue.recent[1].message.contains("first batch"));
        queue.finish("late duplicate completion".into(), Some(first.clone()));
        assert_eq!(
            queue.recent.len(),
            2,
            "a completion belongs only to its active job"
        );
        queue.record("removed before starting".into(), None);
        assert!(queue.recent[0].report.is_none());
        drop(first);
        drop(second);
        for item in 0..RECENT_LIMIT {
            queue.record(format!("later non-batch result {item}"), None);
        }
        assert_eq!(queue.recent.len(), RECENT_LIMIT);
        assert!(first_weak.upgrade().is_none());
        assert!(second_weak.upgrade().is_none());
    }
}
