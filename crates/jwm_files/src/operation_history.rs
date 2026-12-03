//! Persistent transfer history, endpoint review and explicitly confirmed actions.
use crate::{
    copy_operations::Client, device_release, transfer_progress, trash_ui::display_path, wake::Wake,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_file_ops::{
    CancellationOrigin, LocalCopyDestinationReview, NamespaceDestinationReview, NamespaceReview,
    OperationId, OperationKind, OperationRecord, OperationState, PreparedRecovery,
    PreparedReversal, RecoveryAction, RecoveryApplied, RecoveryResolution, ReversalApplied,
    ReversalDirection, SourceHoldReview,
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::{Rc, Weak},
    sync::Arc,
    thread,
};

mod recent;
pub(super) use recent::install_recent;

pub(super) const TITLE: &str = "JWM Files · 文件操作记录";
const PAGE_SIZE: usize = 48;
const RECOVERY_TITLE: &str = "JWM Files · 确认恢复文件操作";
const REVERSAL_TITLE: &str = "JWM Files · 确认撤销或重做";
const RESUME_COPY: &str = "续传复制";

pub(super) fn install(parent: &gtk::ApplicationWindow, client: Arc<Client>) {
    let action = gio::SimpleAction::new("operation-history", None);
    let weak_parent = parent.downgrade();
    let popup = glib::WeakRef::<gtk::Window>::new();
    let loading = Rc::new(RefCell::new(LoadState::default()));
    let reviewing = Rc::new(Cell::new(false));
    let action_busy = Rc::new(Cell::new(false));
    let notice = Rc::new(RefCell::new(None));
    action.connect_activate(move |_, _| {
        let Some(parent) = weak_parent.upgrade() else {
            return;
        };
        if let Some(window) = popup.upgrade().filter(gtk::prelude::WidgetExt::is_visible) {
            window.present();
            return;
        }
        let window = gtk::Window::builder()
            .title(TITLE)
            .default_width(680)
            .default_height(420)
            .transient_for(&parent)
            .destroy_with_parent(true)
            .build();
        window.set_application(parent.application().as_ref());
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let pending = gtk::CheckButton::with_label("仅显示待处理");
        let refresh = gtk::Button::with_label("返回首页并刷新");
        let next = gtk::Button::with_label("下一页");
        next.set_sensitive(false);
        toolbar.append(&pending);
        toolbar.append(&refresh);
        toolbar.append(&next);
        let status = label("");
        status.set_widget_name("jwm-files-operation-history-status");
        let rows = gtk::ListBox::new();
        rows.set_widget_name("jwm-files-operation-history-rows");
        rows.set_selection_mode(gtk::SelectionMode::None);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&rows)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 8);
        layout.set_margin_start(12);
        layout.set_margin_end(12);
        layout.set_margin_top(12);
        layout.set_margin_bottom(12);
        layout.append(&toolbar);
        layout.append(&status);
        let resume_progress = transfer_progress::Panel::new(&layout);
        layout.append(&scroll);
        window.set_child(Some(&layout));
        let panel = Rc::new(Panel {
            client: client.clone(),
            window: window.downgrade(),
            rows: rows.downgrade(),
            status: status.downgrade(),
            pending: pending.downgrade(),
            next: next.downgrade(),
            refresh: refresh.downgrade(),
            cursor: Cell::new(None),
            loading: loading.clone(),
            reviewing: reviewing.clone(),
            action_busy: action_busy.clone(),
            notice: notice.clone(),
            resume_progress,
            resume_transfer: RefCell::new(None),
        });
        let weak_panel = Rc::downgrade(&panel);
        panel.resume_progress.connect_cancel(move || {
            if let Some(panel) = weak_panel.upgrade()
                && let Some(transfer) = panel.resume_transfer.borrow().as_ref()
            {
                transfer.request_cancel(CancellationOrigin::User);
                panel.resume_progress.update(Some((transfer, RESUME_COPY)));
            }
        });
        refresh.connect_clicked(glib::clone!(
            #[strong]
            panel,
            move |_| panel.load(OperationId(0))
        ));
        pending.connect_toggled(glib::clone!(
            #[strong]
            panel,
            move |_| panel.load(OperationId(0))
        ));
        next.connect_clicked(glib::clone!(
            #[strong]
            panel,
            move |_| {
                if let Some(after) = panel.cursor.get() {
                    panel.load(after);
                }
            }
        ));
        popup.set(Some(&window));
        window.present();
        panel.load(OperationId(0));
    });
    parent.add_action(&action);
}

struct Panel {
    client: Arc<Client>,
    window: glib::WeakRef<gtk::Window>,
    rows: glib::WeakRef<gtk::ListBox>,
    status: glib::WeakRef<gtk::Label>,
    pending: glib::WeakRef<gtk::CheckButton>,
    next: glib::WeakRef<gtk::Button>,
    refresh: glib::WeakRef<gtk::Button>,
    cursor: Cell<Option<OperationId>>,
    loading: Rc<RefCell<LoadState>>,
    reviewing: Rc<Cell<bool>>,
    action_busy: Rc<Cell<bool>>,
    notice: Rc<RefCell<Option<String>>>,
    resume_progress: transfer_progress::Panel,
    resume_transfer: RefCell<Option<transfer_progress::Transfer>>,
}

struct HistoryRecord {
    record: OperationRecord,
    recovery: Result<Option<PreparedRecovery>, String>,
    held_recovery: Result<Option<PreparedRecovery>, String>,
    restaging: Result<Option<PreparedRecovery>, String>,
    held_restaging: Result<Option<PreparedRecovery>, String>,
    reversal: Result<Option<PreparedReversal>, String>,
    batch: Result<Option<jwm_file_ops::RenameBatchReview>, String>,
    batch_finish: Result<Option<jwm_file_ops::PreparedRenameBatchFinish>, String>,
    batch_reversal: Result<Option<jwm_file_ops::PreparedBatchReversal>, String>,
}

enum HistoryAction {
    Recovery(PreparedRecovery),
    Reversal(PreparedReversal),
    BatchFinish(Box<jwm_file_ops::PreparedRenameBatchFinish>),
    BatchReversal(Box<jwm_file_ops::PreparedBatchReversal>),
}

impl HistoryAction {
    fn resume_paths(&self) -> Option<(&Path, &Path)> {
        let Self::Recovery(plan) = self else {
            return None;
        };
        match plan.action() {
            RecoveryAction::RestageHeldTransfer { hold, to, .. }
            | RecoveryAction::ResumeHeldRestaging { hold, to, .. } => Some((hold, to)),
            RecoveryAction::RestageMissingTransfer { from, to }
            | RecoveryAction::ResumeCopy { from, to, .. }
            | RecoveryAction::ResumeTreeCopy { from, to, .. }
            | RecoveryAction::ResumeFolderMove { from, to, .. }
            | RecoveryAction::ResumeHeldFolderMove { from, to, .. }
            | RecoveryAction::ResumeRegularMove { from, to, .. }
            | RecoveryAction::ResumeHeldRegularMove { from, to, .. }
            | RecoveryAction::ResumeSymlinkMove { from, to }
            | RecoveryAction::ResumeHeldSymlinkMove { from, to, .. }
            | RecoveryAction::ContinueCopyPublication { from, to }
            | RecoveryAction::ContinueTreeCopyPublication { from, to } => Some((from, to)),
            _ => None,
        }
    }

    fn operation(&self) -> &'static str {
        match self {
            Self::Recovery(plan)
                if matches!(
                    plan.action(),
                    RecoveryAction::CloseUnpublishedRenameBatchMember { .. }
                ) =>
            {
                "结束未发布成员"
            }
            Self::Recovery(plan)
                if matches!(
                    plan.action(),
                    RecoveryAction::FinishSyncedRenameBatchMember { .. }
                ) =>
            {
                "补记已同步改名成员"
            }
            Self::Recovery(plan)
                if matches!(plan.action(), RecoveryAction::RestageHeldTransfer { .. }) =>
            {
                "从保留位置重新暂存"
            }
            Self::Recovery(plan)
                if matches!(plan.action(), RecoveryAction::RestageMissingTransfer { .. }) =>
            {
                "重新暂存"
            }
            Self::Recovery(plan)
                if matches!(
                    plan.action(),
                    RecoveryAction::ResumeRegularMove { .. }
                        | RecoveryAction::ResumeHeldRegularMove { .. }
                        | RecoveryAction::ResumeSymlinkMove { .. }
                        | RecoveryAction::ResumeHeldSymlinkMove { .. }
                        | RecoveryAction::ResumeFolderMove { .. }
                        | RecoveryAction::ResumeHeldFolderMove { .. }
                        | RecoveryAction::ResumeHeldRestaging { .. }
                ) =>
            {
                "继续移动"
            }
            Self::Recovery(plan)
                if matches!(
                    plan.action(),
                    RecoveryAction::ContinueCopyPublication { .. }
                        | RecoveryAction::ContinueTreeCopyPublication { .. }
                ) =>
            {
                "继续发布"
            }
            Self::Recovery(_) if self.resume_paths().is_some() => "续传",
            Self::Recovery(_) => "恢复",
            Self::BatchFinish(_) => "结束批量记录",
            Self::BatchReversal(plan) => match plan.direction() {
                ReversalDirection::Undo => "撤销批量重命名",
                ReversalDirection::Redo => "重做批量重命名",
            },
            Self::Reversal(plan) => match plan.direction() {
                ReversalDirection::Undo => "撤销",
                ReversalDirection::Redo => "重做",
            },
        }
    }

    fn button_title(&self) -> &'static str {
        match self {
            Self::BatchFinish(_) => "结束批量重命名记录",
            Self::BatchReversal(plan) => match plan.direction() {
                ReversalDirection::Undo => "撤销此批量重命名",
                ReversalDirection::Redo => "重做此批量重命名",
            },
            Self::Recovery(plan) => match plan.action() {
                RecoveryAction::CloseUnpublished => "结束未发布操作",
                RecoveryAction::CloseUnpublishedRenameBatchMember { .. } => "结束未发布成员",
                RecoveryAction::FinishSyncedRenameBatchMember { .. } => "补记已同步改名成员",
                RecoveryAction::RestageMissingTransfer { .. } => "重新暂存",
                RecoveryAction::RestageHeldTransfer { .. } => "从保留位置重新暂存",
                RecoveryAction::ResumeHeldRestaging { .. } => "继续从保留位置移动",
                RecoveryAction::RestoreMoveSource { .. } => "恢复保留的源",
                RecoveryAction::FinishSyncedReversal { .. } => "补记已同步的反向操作",
                RecoveryAction::ResumeCopy { .. } => RESUME_COPY,
                RecoveryAction::FinishSyncedCopy { .. } => "补记已同步的复制",
                RecoveryAction::ContinueCopyPublication { .. } => "继续发布复制",
                RecoveryAction::ResumeRegularMove { .. } => "继续移动普通文件",
                RecoveryAction::ResumeHeldRegularMove { .. } => "继续移动保留的源",
                RecoveryAction::ResumeSymlinkMove { .. } => "继续移动符号链接",
                RecoveryAction::ResumeHeldSymlinkMove { .. } => "继续移动保留的符号链接",
                RecoveryAction::FinishRetiredSymlinkMove { .. } => "补记已同步的符号链接移动",
                RecoveryAction::ResumeTreeCopy { .. } => "继续复制文件夹",
                RecoveryAction::FinishSyncedTreeCopy { .. } => "补记已同步的文件夹复制",
                RecoveryAction::ContinueTreeCopyPublication { .. } => "继续发布文件夹",
                RecoveryAction::ResumeFolderMove { .. } => "继续移动文件夹",
                RecoveryAction::ResumeHeldFolderMove { .. } => "继续移动保留的文件夹",
                RecoveryAction::FinishRetiredFolderMove { .. } => "补记已同步的文件夹移动",
                RecoveryAction::FinishRetiredMove { .. } => "补记已退役源的移动",
            },
            Self::Reversal(plan) => match plan.direction() {
                ReversalDirection::Undo => "撤销此操作",
                ReversalDirection::Redo => "重做此操作",
            },
        }
    }

    fn widgets(&self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::BatchReversal(_) => (
                REVERSAL_TITLE,
                "jwm-files-operation-history-batch-reversal",
                "jwm-files-operation-reversal-description",
            ),
            Self::BatchFinish(_) => (
                RECOVERY_TITLE,
                "jwm-files-operation-history-batch-finish",
                "jwm-files-operation-batch-description",
            ),
            Self::Recovery(plan)
                if matches!(plan.action(), RecoveryAction::RestageHeldTransfer { .. }) =>
            {
                (
                    RECOVERY_TITLE,
                    "jwm-files-operation-history-held-restage",
                    "jwm-files-operation-recovery-description",
                )
            }
            Self::Recovery(plan)
                if matches!(plan.action(), RecoveryAction::RestageMissingTransfer { .. }) =>
            {
                (
                    RECOVERY_TITLE,
                    "jwm-files-operation-history-restage",
                    "jwm-files-operation-recovery-description",
                )
            }
            Self::Recovery(_) => (
                RECOVERY_TITLE,
                "jwm-files-operation-history-recover",
                "jwm-files-operation-recovery-description",
            ),
            Self::Reversal(_) => (
                REVERSAL_TITLE,
                "jwm-files-operation-history-reversal",
                "jwm-files-operation-reversal-description",
            ),
        }
    }

    fn description(&self) -> String {
        let mut description = match self {
            Self::BatchReversal(plan) => {
                let action = match plan.direction() {
                    ReversalDirection::Undo => "撤销",
                    ReversalDirection::Redo => "重做",
                };
                let mut text = format!(
                    "{action}批量重命名 #{}，共 {} 项。确认后按下列顺序核对每个文件的身份。目标名称被其他项目占用时停止改名。\n",
                    plan.root_id().0,
                    plan.steps().len()
                );
                for (index, step) in plan.steps().iter().take(128).enumerate() {
                    text.push_str(&format!(
                        "\n{}. 从 {}\n   到 {}",
                        index + 1,
                        display_path(step.from.as_os_str()),
                        display_path(step.to.as_os_str())
                    ));
                }
                text
            }
            Self::BatchFinish(plan) => format!(
                "确认后结束批量重命名 #{} 的记录，补记已核实成员的结果。未开始的名称保持原状。\n{}",
                plan.review().root.id.0,
                batch_review_text(plan.review())
            ),
            Self::Recovery(plan) => match plan.action() {
                RecoveryAction::CloseUnpublished => {
                    format!("结束操作 #{} 的未发布记录。", plan.id().0)
                }
                RecoveryAction::CloseUnpublishedRenameBatchMember { batch, from, to } => format!(
                    "结束批量重命名 #{} 中成员 #{} 的未发布记录。确认后仅更新操作记录，目录中的名称和内容保持不变。批量记录的结束操作需要另行确认。\n原名称 {}\n计划名称 {}",
                    batch.0,
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::FinishSyncedRenameBatchMember { batch, from, to } => format!(
                    "补记批量重命名 #{} 中已同步改名成员 #{} 的完成状态。确认后仅更新操作记录，目录中的名称和内容保持不变。批量记录的结束操作需要另行确认。\n原名称 {}\n已同步名称 {}",
                    batch.0,
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::RestageMissingTransfer { from, to } => format!(
                    "重新暂存操作 #{}。确认后核对原件。旧暂存和目标都不存在时，按原路径开始一次新的尝试。新暂存保存后，上一次的确认失效。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::RestageHeldTransfer { from, to, hold } => format!(
                    "从保留位置重新暂存操作 #{}。旧暂存和目标都不存在时，核对保留的原件并建立新暂存。目标写入并同步后，再移除保留的原件。\n原路径 {}\n保留位置 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(hold.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeHeldRestaging { from, to, hold } => format!(
                    "继续从保留位置移动操作 #{}。确认后核对保留的原件和当前暂存或目标。\n原路径 {}\n保留位置 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(hold.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::RestoreMoveSource { hold, original } => format!(
                    "把操作 #{} 保留的原件移回原位置，已发布的目标副本保留。\n保留位置 {}\n恢复位置 {}\n现有同名项目会阻止恢复。",
                    plan.id().0,
                    display_path(hold.as_os_str()),
                    display_path(original.as_os_str())
                ),
                RecoveryAction::FinishSyncedReversal { from, to } => format!(
                    "操作 #{} 已验证并同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str())
                ),
                RecoveryAction::ResumeCopy {
                    from,
                    to,
                    synced_bytes,
                    total_bytes,
                } => format!(
                    "续传复制 #{}。\n从 {}\n到 {}\n已同步 {} / {}。确认后校验已写入的内容，再继续复制。",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                    glib::format_size_full(*synced_bytes, glib::FormatSizeFlags::IEC_UNITS),
                    glib::format_size_full(*total_bytes, glib::FormatSizeFlags::IEC_UNITS),
                ),
                RecoveryAction::FinishSyncedCopy { from, to } => format!(
                    "复制 #{} 的输出已校验并同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ContinueCopyPublication { from, to } => format!(
                    "继续发布复制 #{}。确认后核对原件。目标已出现时，核对发布记录并重新同步。目标空闲时，核对并发布完整暂存。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeRegularMove {
                    from,
                    to,
                    synced_bytes,
                    total_bytes,
                } => format!(
                    "继续跨挂载移动 #{}。\n从 {}\n到 {}\n已同步 {} / {}。确认后先核对源和目标内容，再移除原件。",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                    glib::format_size_full(*synced_bytes, glib::FormatSizeFlags::IEC_UNITS),
                    glib::format_size_full(*total_bytes, glib::FormatSizeFlags::IEC_UNITS),
                ),
                RecoveryAction::FinishRetiredMove { from, to } => format!(
                    "移动 #{} 的目标与源移除均已验证并同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeSymlinkMove { from, to } => format!(
                    "继续跨挂载符号链接移动 #{}。确认后核对原链接和暂存或已发布的链接。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeHeldSymlinkMove { from, to, hold } => format!(
                    "继续跨挂载符号链接移动 #{}。确认后核对目标链接、保留位置和源删除记录。\n从 {}\n到 {}\n保留位置 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                    display_path(hold.as_os_str()),
                ),
                RecoveryAction::FinishRetiredSymlinkMove { from, to } => format!(
                    "符号链接移动 #{} 的目标和源删除均已同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeHeldRegularMove { from, to, hold } => {
                    let mut description = format!(
                        "继续跨挂载移动 #{}。确认后核对原位置、源保留位置和目标内容，再确认源删除。\n从 {}\n到 {}\n保留位置 {}",
                        plan.id().0,
                        display_path(from.as_os_str()),
                        display_path(to.as_os_str()),
                        display_path(hold.as_os_str()),
                    );
                    if plan.has_pending_regular_retirement() {
                        description.push_str(
                            "\n上次的源删除待核验。若原件已移除，Files 会在核对后同步源目录。",
                        );
                    }
                    description
                }
                RecoveryAction::ResumeHeldFolderMove { from, to, hold } => {
                    let mut description = format!(
                        "继续跨挂载文件夹移动 #{}。确认后核对剩余原件和完整目标树，再继续删除源目录。\n从 {}\n到 {}\n保留位置 {}",
                        plan.id().0,
                        display_path(from.as_os_str()),
                        display_path(to.as_os_str()),
                        display_path(hold.as_os_str()),
                    );
                    if let Some((completed, total, pending)) = plan.folder_retirement_progress() {
                        description
                            .push_str(&format!("\n已移除并同步 {completed} / {total} 个源成员。"));
                        if pending {
                            description.push_str("\n上次还有一项删除待核验。");
                        }
                    }
                    description
                }
                RecoveryAction::ResumeTreeCopy {
                    from,
                    to,
                    completed,
                    entries,
                    member_progress,
                } => {
                    let member = format_member_progress(*member_progress);
                    format!(
                        "继续文件夹复制 #{}。\n从 {}\n到 {}\n已同步成员 {} / {}。{}\n确认后核对源清单和暂存成员，再继续复制。",
                        plan.id().0,
                        display_path(from.as_os_str()),
                        display_path(to.as_os_str()),
                        completed,
                        entries,
                        member,
                    )
                }
                RecoveryAction::FinishSyncedTreeCopy { from, to } => format!(
                    "文件夹复制 #{} 的输出已校验并同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ResumeFolderMove {
                    from,
                    to,
                    completed,
                    entries,
                    member_progress,
                } => format!(
                    "继续跨挂载文件夹移动 #{}。\n从 {}\n到 {}\n已同步成员 {} / {}。{}\n确认后核对完整目标和原件，再移除原件。",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                    completed,
                    entries,
                    format_member_progress(*member_progress),
                ),
                RecoveryAction::FinishRetiredFolderMove { from, to } => format!(
                    "文件夹移动 #{} 的目标及源移除均已同步。确认后补记完成状态。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
                RecoveryAction::ContinueTreeCopyPublication { from, to } => format!(
                    "核对文件夹复制 #{} 的源清单和已绑定的目录。目标空闲时发布完整暂存，目标已出现时完整核验并同步。\n从 {}\n到 {}",
                    plan.id().0,
                    display_path(from.as_os_str()),
                    display_path(to.as_os_str()),
                ),
            },
            Self::Reversal(plan) if plan.is_regular_copy() => format!(
                "{}复制 #{}。\n从 {}\n到 {}\n确认后核对副本内容。目标已有同名项目时保留原状。",
                self.operation(),
                plan.id().0,
                display_path(plan.from().as_os_str()),
                display_path(plan.to().as_os_str())
            ),
            Self::Reversal(plan) => format!(
                "{}操作 #{}。\n从 {}\n到 {}\n现有同名项目会阻止变更。",
                self.operation(),
                plan.id().0,
                display_path(plan.from().as_os_str()),
                display_path(plan.to().as_os_str())
            ),
        };
        if let Self::Recovery(plan) = self
            && let Some(target) = plan.symlink_target()
        {
            let target = display_path(target);
            const TARGET_PREVIEW_CHARS: usize = 384;
            description.push_str("\n链接目标 ");
            if target.chars().count() > TARGET_PREVIEW_CHARS {
                description.extend(target.chars().take(TARGET_PREVIEW_CHARS));
                description.push('…');
            } else {
                description.push_str(&target);
            }
        }
        description
    }

    fn apply(
        self,
        client: &Client,
        transfer: Option<&(Cancellation, transfer_progress::Progress)>,
    ) -> Result<String, String> {
        let operation = self.operation();
        match self {
            Self::Recovery(plan) => {
                let batch_member_close = matches!(
                    plan.action(),
                    RecoveryAction::CloseUnpublishedRenameBatchMember { .. }
                );
                client
                    .apply_recovery(plan, transfer)
                    .map(|result| match result {
                        RecoveryApplied::ClosedUnpublished if batch_member_close => {
                            "已结束未发布成员的记录，目录名称保持不变。".into()
                        }
                        RecoveryApplied::ClosedUnpublished => "已结束未发布的操作。".into(),
                        RecoveryApplied::FinishedSyncedRenameBatchMember => {
                            "已补记已同步改名成员的完成状态，目录名称保持不变。".into()
                        }
                        RecoveryApplied::RestagedTransferCompleted => {
                            "重新暂存的操作已完成。".into()
                        }
                        RecoveryApplied::RestagingStopped(detail) => {
                            format!("重新暂存已停止。{detail}")
                        }
                        RecoveryApplied::RestagingNeedsReview(detail) => {
                            format!("重新暂存结果待复核。{detail}")
                        }
                        RecoveryApplied::FinishedSyncedReversal => {
                            "已补记反向操作的完成状态。".into()
                        }
                        RecoveryApplied::SourceRestored => {
                            "保留的源已恢复到原位置，目标副本保留。".into()
                        }
                        RecoveryApplied::SourceRestoreNeedsReview(detail) => {
                            format!("源恢复结果需要核对。{detail}")
                        }
                        RecoveryApplied::CopyResumed => "续传复制已完成。".into(),
                        RecoveryApplied::CopyPublicationFinished => "已补记复制完成状态。".into(),
                        RecoveryApplied::CopyPublicationContinued => "复制发布已完成。".into(),
                        RecoveryApplied::RegularMoveResumed => "普通文件移动已完成。".into(),
                        RecoveryApplied::SymlinkMoveResumed => "符号链接移动已完成。".into(),
                        RecoveryApplied::RetiredSymlinkMoveFinished => {
                            "已补记符号链接移动完成状态。".into()
                        }
                        RecoveryApplied::SymlinkMoveStopped(detail) => {
                            format!("符号链接移动已停止。{detail}")
                        }
                        RecoveryApplied::SymlinkMoveNeedsReview(detail) => {
                            format!("符号链接移动结果需要核对。{detail}")
                        }
                        RecoveryApplied::TreeCopyResumed => "文件夹复制已完成。".into(),
                        RecoveryApplied::TreeCopyPublicationContinued => {
                            "文件夹发布已完成。".into()
                        }
                        RecoveryApplied::TreeCopyPublicationFinished => {
                            "已补记文件夹复制完成状态。".into()
                        }
                        RecoveryApplied::FolderMoveResumed => "文件夹移动已完成。".into(),
                        RecoveryApplied::RetiredFolderMoveFinished => {
                            "已补记文件夹移动完成状态。".into()
                        }
                        RecoveryApplied::FolderMoveStopped(detail) => {
                            format!("文件夹移动已停止。{detail}")
                        }
                        RecoveryApplied::FolderMoveNeedsReview(detail) => {
                            format!("文件夹移动结果需要核对。{detail}")
                        }
                        RecoveryApplied::TreeCopyResumeStopped(detail) => {
                            format!("文件夹复制已停止。{detail}")
                        }
                        RecoveryApplied::TreeCopyResumeNeedsReview(detail) => {
                            format!("文件夹复制结果需要核对。{detail}")
                        }
                        RecoveryApplied::RetiredMoveFinished => "已补记移动完成状态。".into(),
                        RecoveryApplied::RegularMoveStopped(detail) => {
                            format!("继续移动已停止。{detail}")
                        }
                        RecoveryApplied::RegularMoveNeedsReview(detail) => {
                            format!("移动结果需要核对。{detail}")
                        }
                        RecoveryApplied::CopyResumeStopped(detail) => {
                            format!("{operation}已停止。{detail}")
                        }
                        RecoveryApplied::CopyResumeNeedsReview(detail) => {
                            format!("{operation}结果需要核对。{detail}")
                        }
                    })
            }
            Self::BatchReversal(plan) => {
                client
                    .apply_batch_reversal(*plan)
                    .map(|result| match result {
                        jwm_file_ops::BatchReversalApplied::Undone => "已撤销此批量重命名。".into(),
                        jwm_file_ops::BatchReversalApplied::Redone => "已重做此批量重命名。".into(),
                        jwm_file_ops::BatchReversalApplied::NeedsReview(detail) => {
                            format!("批量撤销或重做结果需要核对。{detail}")
                        }
                    })
            }
            Self::BatchFinish(plan) => client
                .apply_rename_batch_finish(*plan)
                .map(|review| format!("已结束批量重命名记录。{}", batch_review_text(&review))),
            Self::Reversal(plan) => client.apply_reversal(plan).map(|result| match result {
                ReversalApplied::Undone => "已撤销此操作。".into(),
                ReversalApplied::Redone => "已重做此操作。".into(),
                ReversalApplied::NeedsReview(detail) => format!("撤销或重做结果需要核对。{detail}"),
            }),
        }
    }
}

fn format_member_progress(progress: Option<(u64, u64)>) -> String {
    progress.map_or_else(String::new, |(bytes, total)| {
        format!(
            "\n当前文件已同步 {} / {}。",
            glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS),
            glib::format_size_full(total, glib::FormatSizeFlags::IEC_UNITS),
        )
    })
}

#[derive(Default)]
struct LoadState {
    active: bool,
    waiting: Option<(Weak<Panel>, OperationId)>,
}

impl Panel {
    fn load(self: &Rc<Self>, after: OperationId) {
        let (Some(status), Some(pending), Some(next), Some(refresh)) = (
            self.status.upgrade(),
            self.pending.upgrade(),
            self.next.upgrade(),
            self.refresh.upgrade(),
        ) else {
            return;
        };
        if self.action_busy.get() {
            self.loading.borrow_mut().waiting = Some((Rc::downgrade(self), after));
            self.action_controls(false);
            status.set_text("请先完成当前操作确认或等待执行结果。");
            return;
        }
        {
            let mut loading = self.loading.borrow_mut();
            if loading.active {
                loading.waiting = Some((Rc::downgrade(self), after));
                status.set_text("正在读取操作记录…");
                return;
            }
            loading.active = true;
        }
        status.set_text("正在读取操作记录…");
        if let Some(rows) = self.rows.upgrade() {
            rows.set_sensitive(false);
        }
        pending.set_sensitive(false);
        next.set_sensitive(false);
        refresh.set_sensitive(false);
        let filter = pending.is_active();
        let client = self.client.clone();
        let (send, receive) = futures_channel::oneshot::channel();
        if thread::Builder::new()
            .name("jwm-files-operation-history".into())
            .spawn(move || {
                let result = client.records(after, PAGE_SIZE + 1, filter).map(|records| {
                    records
                        .into_iter()
                        .enumerate()
                        .map(|(position, record)| {
                            let recovery = if position < PAGE_SIZE && !record.state.is_terminal() && record.intent.kind != OperationKind::BatchRename {
                                client.prepare_recovery(record.id)
                            } else {
                                Ok(None)
                            };
                            let held_recovery = if (record.move_regular.is_some()
                                || record.move_symlink.is_some() || record.move_tree.is_some())
                                && matches!(&recovery, Ok(Some(plan)) if matches!(plan.action(), RecoveryAction::RestoreMoveSource { .. }))
                            {
                                client.prepare_held_move_recovery(record.id)
                            } else {
                                Ok(None)
                            };
                            let restaging = if matches!(&recovery, Ok(Some(_))) {
                                client.prepare_missing_transfer_restart(record.id)
                            } else {
                                Ok(None)
                            };
                            let held_restaging = if matches!(&recovery, Ok(Some(_)))
                                && (record.mutation_progress.move_hold_binding.is_some() || record.held_restaging.is_some())
                            {
                                client.prepare_missing_held_transfer_restart(record.id)
                            } else {
                                Ok(None)
                            };
                            let reversal = if position < PAGE_SIZE
                                && record.reversal_link.is_none()
                                && (record.reversal_evidence.is_some()
                                    || (record.intent.kind == OperationKind::Copy
                                        && record.state == OperationState::Completed
                                        && record.copy_sync.is_some()))
                            {
                                client.prepare_reversal(record.id)
                            } else {
                                Ok(None)
                            };
                            let batch = if record.intent.kind == OperationKind::BatchRename { client.inspect_rename_batch(record.id) } else { Ok(None) };
                            let batch_finish = if position < PAGE_SIZE && record.intent.kind == OperationKind::BatchRename && !record.state.is_terminal() { client.prepare_rename_batch_finish(record.id) } else { Ok(None) };
                            let batch_reversal = if position < PAGE_SIZE && record.intent.kind == OperationKind::BatchRename {
                                client.prepare_batch_reversal(record.id).map(|plan| plan.filter(|plan| plan.root_id() == record.id && plan.steps().len() <= 128))
                            } else { Ok(None) };
                            HistoryRecord {
                                batch_reversal,
                                batch,
                                batch_finish,
                                record,
                                recovery,
                                held_recovery,
                                restaging,
                                held_restaging,
                                reversal,
                            }
                        })
                        .collect::<Vec<_>>()
                });
                let _ = send.send(result);
            })
            .is_err()
        {
            self.loading.borrow_mut().active = false;
            if let Some(rows) = self.rows.upgrade() {
                rows.set_sensitive(true);
            }
            pending.set_sensitive(true);
            refresh.set_sensitive(true);
            status.set_text("无法启动操作记录读取。");
            return;
        }
        let panel = self.clone();
        glib::spawn_future_local(async move {
            let result = receive.await;
            let waiting = {
                let mut loading = panel.loading.borrow_mut();
                loading.active = false;
                loading.waiting.take()
            };
            let reload_waiting = || {
                if let Some((panel, after)) = waiting
                    && let Some(panel) = panel.upgrade()
                    && panel
                        .window
                        .upgrade()
                        .is_some_and(|window| window.is_visible())
                {
                    panel.load(after);
                }
            };
            if panel
                .window
                .upgrade()
                .is_none_or(|window| !window.is_visible())
            {
                reload_waiting();
                return;
            }
            pending.set_sensitive(true);
            refresh.set_sensitive(true);
            let Some(rows) = panel.rows.upgrade() else {
                reload_waiting();
                return;
            };
            while let Some(row) = rows.first_child() {
                rows.remove(&row);
            }
            match result {
                Ok(Ok(mut records)) => {
                    let more = records.len() > PAGE_SIZE;
                    records.truncate(PAGE_SIZE);
                    panel
                        .cursor
                        .set(records.last().filter(|_| more).map(|row| row.record.id));
                    next.set_sensitive(more);
                    status.set_text(if records.is_empty() && filter {
                        "没有待处理的文件操作。"
                    } else if records.is_empty() {
                        "没有文件操作记录。"
                    } else {
                        "核对只读取当前目标的身份和属性。"
                    });
                    for row in records {
                        append_record(&rows, &panel, row);
                    }
                    if let Some(notice) = panel.notice.borrow_mut().take() {
                        status.set_text(&notice);
                    }
                }
                Ok(Err(error)) => status.set_text(&format!("无法读取操作记录：{error}")),
                Err(_) => status.set_text("操作记录读取未返回结果。"),
            }
            rows.set_sensitive(true);
            reload_waiting();
        });
    }

    fn action_controls(&self, available: bool) {
        if let Some(button) = self.refresh.upgrade() {
            button.set_sensitive(available);
        }
        if let Some(button) = self.pending.upgrade() {
            button.set_sensitive(available);
        }
        if let Some(button) = self.next.upgrade() {
            button.set_sensitive(available && self.cursor.get().is_some());
        }
    }

    fn finish_action(self: &Rc<Self>, notice: String) {
        self.action_busy.set(false);
        self.resume_transfer.borrow_mut().take();
        self.resume_progress.update(None);
        self.action_controls(true);
        *self.notice.borrow_mut() = Some(notice);
        let waiting = self.loading.borrow_mut().waiting.take();
        if let Some((panel, after)) = waiting
            && let Some(panel) = panel.upgrade()
            && panel
                .window
                .upgrade()
                .is_some_and(|window| window.is_visible())
        {
            panel.load(after);
        } else if self
            .window
            .upgrade()
            .is_some_and(|window| window.is_visible())
        {
            self.load(OperationId(0));
        }
    }

    fn confirm_action(self: &Rc<Self>, plan: HistoryAction) {
        let Some(window) = self
            .window
            .upgrade()
            .filter(gtk::prelude::WidgetExt::is_visible)
        else {
            return;
        };
        if self.loading.borrow().active || self.action_busy.replace(true) {
            return;
        }
        self.action_controls(false);
        let operation = plan.operation();
        let panel = self.clone();
        confirm_plan(&window, plan, move |plan| match plan {
            Some(plan) => panel.apply_action(plan),
            None => panel.finish_action(format!("{operation}已取消。")),
        });
    }

    fn apply_action(self: &Rc<Self>, plan: HistoryAction) {
        let client = self.client.clone();
        let operation = plan.operation();
        let resume_guard = match plan
            .resume_paths()
            .map(|(source, target)| device_release::hold_transfer(&[source, target]))
            .transpose()
        {
            Ok(guard) => guard,
            Err(error) => {
                self.finish_action(error.to_owned());
                return;
            }
        };
        let hold = self
            .window
            .upgrade()
            .and_then(|window| window.application())
            .map(|app| app.hold());
        if let Some(status) = self.status.upgrade() {
            status.set_text(&format!("正在执行已确认的{operation}…"));
        }
        let transfer = resume_guard.is_some().then(|| self.start_resume_progress());
        let (send, receive) = futures_channel::oneshot::channel();
        if let Err(error) = thread::Builder::new()
            .name("jwm-files-operation-recovery".into())
            .spawn(move || {
                let _ = send.send(plan.apply(&client, transfer.as_ref()));
            })
        {
            self.finish_action(format!("无法启动{operation}任务：{error}"));
            return;
        }
        let panel = self.clone();
        glib::spawn_future_local(async move {
            let result = receive.await;
            drop(hold);
            drop(resume_guard);
            let notice = match result {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => {
                    format!("{operation}未确认完成。{error} 请核对当前记录和文件位置。")
                }
                Err(_) => format!("{operation}任务未返回结果，请核对操作记录与起止位置。"),
            };
            panel.finish_action(notice);
        });
    }

    fn start_resume_progress(self: &Rc<Self>) -> (Cancellation, transfer_progress::Progress) {
        let (wake, mut notifications) = Wake::channel();
        let transfer = transfer_progress::Transfer::new(wake, String::new());
        let worker = (transfer.cancel.clone(), transfer.progress.clone());
        self.resume_progress.update(Some((&transfer, RESUME_COPY)));
        self.resume_transfer.replace(Some(transfer));
        let panel = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while notifications.recv().await.is_ok() {
                let Some(panel) = panel.upgrade() else {
                    break;
                };
                let transfer = panel.resume_transfer.borrow();
                panel
                    .resume_progress
                    .update(transfer.as_ref().map(|transfer| (transfer, RESUME_COPY)));
            }
        });
        worker
    }
}

fn confirm_plan(
    parent: &gtk::Window,
    plan: HistoryAction,
    finish: impl FnOnce(Option<HistoryAction>) + 'static,
) {
    let (title, _, description_name) = plan.widgets();
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let cancel = dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button(plan.button_title(), gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let description = label(&plan.description());
    description.set_widget_name(description_name);
    description.set_margin_top(12);
    description.set_margin_bottom(12);
    description.set_margin_start(12);
    description.set_margin_end(12);
    dialog.content_area().append(&description);

    let pending = Rc::new(RefCell::new(Some((plan, finish))));
    dialog.connect_response({
        let (parent, pending) = (parent.downgrade(), pending.clone());
        move |dialog, response| {
            let Some((plan, finish)) = pending.borrow_mut().take() else {
                return;
            };
            let accepted = response == gtk::ResponseType::Accept
                && parent.upgrade().is_some_and(|parent| parent.is_visible());
            dialog.destroy();
            finish(accepted.then_some(plan));
        }
    });
    dialog.connect_destroy(move |_| {
        let result = pending.borrow_mut().take();
        if let Some((_, finish)) = result {
            finish(None);
        }
    });
    dialog.present();
    cancel.grab_focus();
}

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_selectable(true);
    label
}

fn batch_review_text(review: &jwm_file_ops::RenameBatchReview) -> String {
    let completed = review
        .members
        .iter()
        .filter(|member| member.is_confirmed())
        .count();
    let unstarted = review
        .members
        .iter()
        .filter(|member| member.operation.is_none())
        .count();
    format!(
        "计划 {} 项 · 已完成 {completed} 项 · 未开始 {unstarted} 项 · 其他已尝试 {} 项。",
        review.members.len(),
        review.members.len() - completed - unstarted
    )
}

fn batch_member_text(review: &jwm_file_ops::RenameBatchReview) -> String {
    let mut text = review
        .root
        .intent
        .destination
        .as_ref()
        .map_or_else(String::new, |target| {
            format!("目录 {}", display_path(target.directory.path.as_os_str()))
        });
    for (index, member) in review.members.iter().enumerate() {
        let state = match &member.operation {
            Some(record) if record.state == OperationState::Completed && !member.is_confirmed() => {
                "完成见证待核查"
            }
            Some(record) => state_text(record.state),
            None => "未开始",
        };
        let dependency = member.member.dependency.map_or(String::new(), |ordinal| {
            format!(" · 依赖第 {} 项", ordinal + 1)
        });
        let source = &member.member.source.path;
        text.push_str(&format!(
            "\n{}. {} → {} · {state}{dependency}",
            index + 1,
            display_path(source.file_name().unwrap_or(source.as_os_str())),
            display_path(&member.member.target)
        ));
    }
    text
}

fn append_record(rows: &gtk::ListBox, panel: &Rc<Panel>, entry: HistoryRecord) {
    let HistoryRecord {
        record,
        recovery,
        held_recovery,
        restaging,
        held_restaging,
        reversal,
        batch,
        batch_finish,
        batch_reversal,
    } = entry;
    let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
    row.set_margin_start(8);
    row.set_margin_end(8);
    row.set_margin_top(6);
    row.set_margin_bottom(6);
    let id = record.id;
    let kind = record.intent.kind;
    let state = match record.recovery_resolution {
        Some(RecoveryResolution::SourceRestored) => "已恢复源",
        Some(RecoveryResolution::ClosedUnpublished) => "已结束未发布",
        None => state_text(record.state),
    };
    row.append(&label(&format!(
        "#{} · {} · {}",
        id.0,
        kind_text(kind),
        state
    )));
    match batch {
        Ok(Some(review)) => {
            let summary = label(&batch_review_text(&review));
            summary.set_widget_name("jwm-files-operation-history-batch-review");
            row.append(&summary);
            let members = gtk::Expander::new(Some("查看批量成员"));
            members.set_widget_name("jwm-files-operation-history-batch-members");
            members.connect_expanded_notify(move |expander| {
                if expander.is_expanded() && expander.child().is_none() {
                    expander.set_child(Some(&label(&batch_member_text(&review))));
                }
            });
            row.append(&members);
        }
        Ok(None) => {}
        Err(error) => row.append(&label(&format!("批量成员核对暂不可用：{error}"))),
    }
    match batch_reversal {
        Ok(Some(plan)) => append_action(&row, panel, HistoryAction::BatchReversal(Box::new(plan))),
        Ok(None) => {}
        Err(error) => row.append(&label(&format!("批量撤销或重做预览暂不可用：{error}"))),
    }
    match batch_finish {
        Ok(Some(plan)) => append_action(&row, panel, HistoryAction::BatchFinish(Box::new(plan))),
        Ok(None) => {}
        Err(error) => row.append(&label(&format!("批量结束预览暂不可用：{error}"))),
    }
    if let Some(link) = &record.reversal_link {
        let direction = match link.direction {
            ReversalDirection::Undo => "撤销",
            ReversalDirection::Redo => "重做",
        };
        let lineage = label(&format!(
            "操作链 #{} · 前一步 #{} · {direction}",
            link.root.0, link.previous.0
        ));
        lineage.set_widget_name("jwm-files-operation-history-lineage");
        row.append(&lineage);
    }
    if let Some(source) = record.intent.sources.first() {
        row.append(&label(&format!(
            "源：{}",
            display_path(source.path.as_os_str())
        )));
    }
    let checkpointed = record
        .mutation_progress
        .move_destination_synced
        .as_ref()
        .or(record.mutation_progress.publication_candidate.as_ref());
    let has_exact_target = record.namespace_output.is_some()
        || checkpointed.is_some()
        || record
            .intent
            .destination
            .as_ref()
            .is_some_and(|target| target.name.is_some());
    if let Some(destination) = record.intent.destination {
        let name = record
            .namespace_output
            .as_ref()
            .or(checkpointed)
            .map(|output| &output.name)
            .or(destination.name.as_ref());
        let path = name.map_or_else(
            || destination.directory.path.clone(),
            |name| destination.directory.path.join(name),
        );
        row.append(&label(&format!("目标：{}", display_path(path.as_os_str()))));
    }
    if let Some(hold) = record
        .mutation_progress
        .move_retirement
        .as_ref()
        .or_else(|| record.held_restaging.as_ref().map(|held| &held.hold))
    {
        row.append(&label(&format!(
            "预留的源保留位置：{}",
            display_path(hold.path.as_os_str())
        )));
    }
    if let Some(attempt) = &record.restaging {
        row.append(&label(&format!("已重新暂存 {} 次。", attempt.attempts)));
    }
    if !record.detail.is_empty() {
        row.append(&label(&record.detail));
    }
    if has_exact_target {
        let inspect = gtk::Button::with_label("核对当前目标");
        inspect.set_halign(gtk::Align::Start);
        inspect.set_widget_name("jwm-files-operation-history-review");
        let feedback = label("");
        feedback.set_widget_name("jwm-files-operation-history-review-status");
        feedback.set_visible(false);
        let client = panel.client.clone();
        let busy = panel.reviewing.clone();
        let weak_feedback = feedback.downgrade();
        inspect.connect_clicked(move |_| {
            let Some(feedback) = weak_feedback.upgrade() else {
                return;
            };
            feedback.set_visible(true);
            if busy.replace(true) {
                feedback.set_text("另一条记录正在核对。");
                return;
            }
            feedback.set_text("正在核对目标…");
            let (send, receive) = futures_channel::oneshot::channel();
            let client = client.clone();
            if thread::Builder::new()
                .name("jwm-files-operation-review".into())
                .spawn(move || {
                    let result = if kind == OperationKind::Copy {
                        client
                            .review(id)
                            .map(|review| review_text(review.destination).to_owned())
                    } else {
                        client.review_namespace(id).map(namespace_review_message)
                    };
                    let _ = send.send(result);
                })
                .is_err()
            {
                busy.set(false);
                feedback.set_text("无法启动目标核对。");
                return;
            }
            let (busy, feedback) = (busy.clone(), feedback.downgrade());
            glib::spawn_future_local(async move {
                let result = receive.await;
                busy.set(false);
                let Some(feedback) = feedback.upgrade() else {
                    return;
                };
                match result {
                    Ok(Ok(result)) => feedback.set_text(&result),
                    Ok(Err(error)) => feedback.set_text(&format!("无法核对记录：{error}")),
                    Err(_) => feedback.set_text("目标核对未返回结果。"),
                }
            });
        });
        row.append(&inspect);
        row.append(&feedback);
    }
    for plan in [recovery, held_recovery, restaging, held_restaging] {
        match plan {
            Ok(Some(plan)) => append_action(&row, panel, HistoryAction::Recovery(plan)),
            Ok(None) => {}
            Err(error) => row.append(&label(&format!("恢复预览暂不可用：{error}"))),
        }
    }
    if record.reversal_link.is_none() {
        match reversal {
            Ok(Some(plan)) => append_action(&row, panel, HistoryAction::Reversal(plan)),
            Ok(None) => {}
            Err(error) => row.append(&label(&format!("撤销或重做预览暂不可用：{error}"))),
        }
    }
    rows.append(&row);
}

fn append_action(row: &gtk::Box, panel: &Rc<Panel>, plan: HistoryAction) {
    let button = gtk::Button::with_label(plan.button_title());
    button.set_widget_name(plan.widgets().1);
    button.set_halign(gtk::Align::Start);
    let plan = Rc::new(RefCell::new(Some(plan)));
    button.connect_clicked({
        let panel = panel.clone();
        move |button| {
            if panel.loading.borrow().active || panel.action_busy.get() {
                return;
            }
            let Some(plan) = plan.borrow_mut().take() else {
                return;
            };
            button.set_sensitive(false);
            panel.confirm_action(plan);
        }
    });
    row.append(&button);
}

fn kind_text(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::Copy => "复制",
        OperationKind::Move => "移动",
        OperationKind::Delete => "删除",
        OperationKind::Trash => "移到回收站",
        OperationKind::Restore => "恢复",
        OperationKind::Rename => "重命名",
        OperationKind::BatchRename => "批量重命名",
        OperationKind::CreateDirectory => "创建文件夹",
        OperationKind::SetPermissions => "修改权限",
        OperationKind::CreateFile => "创建文件",
        OperationKind::CreateSymlink => "创建符号链接",
        OperationKind::CompressArchive => "压缩",
        OperationKind::ExtractArchive => "解压",
        OperationKind::CopyTree => "复制文件夹",
        OperationKind::CopySymlink => "复制符号链接",
        OperationKind::Duplicate => "创建副本",
        OperationKind::CopyWithRecord => "复制并保留记录",
    }
}

fn state_text(state: OperationState) -> &'static str {
    match state {
        OperationState::Created => "已记录",
        OperationState::Prepared => "已准备",
        OperationState::Running => "执行中或已中断",
        OperationState::Committing => "结果待核对",
        OperationState::Completed => "已完成",
        OperationState::Failed => "未发布",
        OperationState::Cancelled => "已取消",
        OperationState::NeedsRecovery => "待恢复核查",
    }
}

fn namespace_review_text(result: NamespaceDestinationReview) -> &'static str {
    use NamespaceDestinationReview::*;
    match result {
        UnsupportedOperation => "此记录没有可核对的目标。",
        BeforeMutationGate => "记录尚未进入文件变更阶段，未读取目标。",
        AmbiguousMutationGate => "缺少可核对的文件变更阶段记录。",
        ParentUnavailable => "无法打开记录中的目标目录。可能尚未挂载。",
        ParentChanged => "目标目录已变化。",
        DestinationAbsent => "目前未找到目标。历史文件变更结果仍需核对。",
        DestinationUnavailable => "无法读取当前目标的身份。",
        DestinationChangedDuringReview => "目标在核对期间发生变化。",
        RecordedOutputIdentity { matches: true } => {
            "当前目标的设备号和 inode 与保存的输出记录一致。"
        }
        RecordedOutputIdentity { matches: false } => "当前目标与保存的输出身份不同。",
        PublicationCandidateIdentity { matches: true } => {
            "当前目标与发布候选的记录身份一致，最终提交状态仍需核对。"
        }
        PublicationCandidateIdentity { matches: false } => "当前目标与发布候选的记录身份不同。",
        DestinationPresent {
            matches_source: Some(true),
        } => "当前目标的设备号和 inode 与记录中的源一致。",
        DestinationPresent {
            matches_source: Some(false),
        } => "当前目标的设备号或 inode 与记录中的源不同。",
        DestinationPresent {
            matches_source: None,
        } => "当前目标存在，缺少可比对的历史输出身份。",
    }
}

fn namespace_review_message(review: NamespaceReview) -> String {
    let destination = namespace_review_text(review.destination);
    let hold = match review.source_hold {
        None => return destination.to_owned(),
        Some(SourceHoldReview::Unavailable) => " 无法核对预留的源保留位置。",
        Some(SourceHoldReview::Absent) => " 当前在预留位置未找到源项目。",
        Some(SourceHoldReview::CurrentIdentity { matches: true }) => {
            " 预留位置的当前项目与记录的源身份一致。"
        }
        Some(SourceHoldReview::CurrentIdentity { matches: false }) => {
            " 预留位置的当前项目与记录的源身份不同。"
        }
    };
    format!("{destination}{hold}")
}

fn review_text(result: LocalCopyDestinationReview) -> &'static str {
    use LocalCopyDestinationReview::*;
    match result {
        UnsupportedOperation => "此操作暂不支持目标核对。",
        BeforePublicationGate => "记录尚未进入发布阶段，未读取目标。",
        AmbiguousPublicationGate => "发布证据不完整，无法确定当前目标的归属。",
        ParentUnavailable(_) => "无法打开记录中的目标目录。可能尚未挂载。",
        ParentChanged => "目标目录已变化。",
        DestinationAbsent => "目标目前不存在，无法据此确定是否曾发布。",
        DestinationUnavailable(_) => "无法读取当前目标的属性。",
        DestinationChanged => "当前目标身份或类型与暂存输出不同。",
        CurrentOutputObserved {
            recorded_observation_matches: Some(true),
            ..
        } => "当前目标身份和属性与发布记录一致。文件内容未重新验证。",
        CurrentOutputObserved {
            recorded_observation_matches: Some(false),
            ..
        } => "当前目标身份与记录一致，属性已有变化。",
        CurrentOutputObserved {
            recorded_observation_matches: None,
            ..
        } => "当前目标身份与暂存输出一致。缺少发布时的属性记录。",
    }
}

#[cfg(test)]
#[path = "operation_history_batch_reversal_acceptance.rs"]
mod batch_reversal_acceptance;

#[cfg(test)]
#[path = "operation_history_batch_member_acceptance.rs"]
mod batch_member_acceptance;

#[cfg(test)]
#[path = "operation_history_resume_acceptance.rs"]
mod resume_acceptance;

#[cfg(test)]
#[path = "operation_history_copy_publication_acceptance.rs"]
mod copy_publication_acceptance;

#[cfg(test)]
#[path = "operation_history_regular_move_acceptance.rs"]
mod regular_move_acceptance;

#[cfg(test)]
#[path = "operation_history_symlink_move_acceptance.rs"]
mod symlink_move_acceptance;

#[cfg(test)]
#[path = "operation_history_restaging_acceptance.rs"]
mod restaging_acceptance;

#[cfg(test)]
#[path = "operation_history_held_republish_acceptance.rs"]
mod held_republish_acceptance;

#[cfg(test)]
#[path = "operation_history_tree_copy_acceptance.rs"]
mod tree_copy_acceptance;

#[cfg(test)]
#[path = "operation_history_folder_move_acceptance.rs"]
mod folder_move_acceptance;

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{DirectoryHandle, FileIdentity, open_files_operation_state_root};
    use jwm_file_ops::{
        Destination, FileReference, MutationCheckpoint, MutationEffect, MutationExecution,
        NamespaceOutput, OperationIntent, OperationService, OperationStore,
    };
    use std::{
        ffi::OsString,
        fs,
        os::unix::{
            ffi::OsStringExt,
            fs::{DirBuilderExt, MetadataExt},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    #[test]
    #[ignore = "requires a private native display"]
    fn native_history_reviews_dynamic_checkpoint_without_final_receipt() {
        gtk::init().unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![root.clone()];
            let mut child = root.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                widgets.extend(descendants(&widget));
            }
            widgets
        }
        fn await_condition(mut check: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !check() {
                assert!(Instant::now() < deadline, "operation history timed out");
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(4));
            }
        }
        fn identity(path: &Path) -> FileIdentity {
            let metadata = fs::symlink_metadata(path).unwrap();
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("jwm-native-history-{}-{nonce}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let root = open_files_operation_state_root(Some(&fixture.0), None, true).unwrap();
        let directory = DirectoryHandle::open(&fixture.0).unwrap();
        let source = fixture.0.join("source");
        let stage = fixture.0.join("stage");
        fs::write(&source, b"original").unwrap();
        fs::write(&stage, b"published payload").unwrap();
        let output = NamespaceOutput {
            name: OsString::from_vec(b"actual-\xff.zip".to_vec()),
            identity: identity(&stage),
        };
        let target = fixture.0.join(&output.name);
        let service = OperationService::new(OperationStore::open(&root).unwrap());
        let request = OperationIntent {
            kind: OperationKind::CompressArchive,
            sources: vec![FileReference {
                path: source.clone(),
                identity: identity(&source),
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: fixture.0.clone(),
                    identity: directory.identity(),
                },
                name: None,
            }),
        };
        let result = service
            .execute_mutation_checkpointed(
                service.issue_request_key().unwrap(),
                request,
                "",
                |checkpoint| {
                    checkpoint(MutationCheckpoint::PublicationCandidate(output)).unwrap();
                    fs::hard_link(&stage, &target).unwrap();
                    directory.sync_entries().unwrap();
                    (
                        MutationExecution {
                            value: (),
                            effect: MutationEffect::NeedsReview,
                            detail: "fixture".into(),
                        },
                        None,
                    )
                },
            )
            .unwrap();
        assert!(result.record_error.is_none());
        let before = service.get(result.id).unwrap().unwrap();
        assert!(before.namespace_output.is_none());

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.CheckpointHistoryAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::new(&app);
        install(&parent, Arc::new(Client::for_profile(&fixture.0, None)));
        parent.present();
        gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
        let popup = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some(TITLE))
            .unwrap();
        let exact = display_path(target.as_os_str());
        await_condition(|| {
            descendants(popup.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.text().contains(&exact))
            })
        });
        let inspect = descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.widget_name() == "jwm-files-operation-history-review")
            .unwrap();
        inspect.emit_clicked();
        await_condition(|| {
            descendants(popup.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast::<gtk::Label>()
                    .is_ok_and(|label| label.text().contains("发布候选的记录身份一致"))
            })
        });
        assert_eq!(fs::read(target).unwrap(), b"published payload");
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert_eq!(service.get(result.id).unwrap(), Some(before));
        popup.close();
        parent.close();
    }

    #[test]
    #[ignore = "requires a private native display and isolated session bus"]
    fn native_history_recovery_requires_consent_and_rejects_duplicate_response() {
        use jwm_file_core::{Cancellation, CopyDestination, CopyProgress, CopySource};
        use jwm_file_ops::{CancellationOrigin, LocalCopyRequest};
        use std::{
            ffi::OsStr,
            panic::{AssertUnwindSafe, catch_unwind},
        };

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![root.clone()];
            let mut next = root.first_child();
            while let Some(child) = next {
                next = child.next_sibling();
                widgets.extend(descendants(&child));
            }
            widgets
        }
        fn until(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "recovery consent acceptance timed out"
                );
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(4));
            }
        }
        fn identity(path: &Path) -> FileIdentity {
            let metadata = fs::symlink_metadata(path).unwrap();
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        gtk::init().unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-recovery-consent-{}-{stamp}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let root = open_files_operation_state_root(Some(&fixture.0), None, true).unwrap();
        let directory = DirectoryHandle::open(&fixture.0).unwrap();
        let source = fixture.0.join("source");
        fs::write(&source, b"source remains intact").unwrap();
        let service = OperationService::new(OperationStore::open(&root).unwrap());
        let key = service.issue_request_key().unwrap();
        let failed_worker = catch_unwind(AssertUnwindSafe(|| {
            service.execute_local_copy(
                LocalCopyRequest {
                    request_key: key,
                    source: CopySource {
                        parent: &directory,
                        displayed_parent: &fixture.0,
                        name: OsStr::new("source"),
                        expected_file: identity(&source),
                    },
                    destination: CopyDestination {
                        displayed_parent: &fixture.0,
                        name: OsStr::new("output"),
                    },
                    target: &directory,
                    journal_paths: None,
                    cancellation_origin: CancellationOrigin::System,
                },
                &Cancellation::default(),
                &|progress| {
                    if matches!(progress, CopyProgress::Staging { .. }) {
                        panic!("intentional interrupted staging fixture");
                    }
                },
            )
        }));
        assert!(failed_worker.is_err());
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(before.state, OperationState::Running);
        assert!(!fixture.0.join("output").exists());
        // Raw legacy records have no executor provenance and receive no action.
        let legacy = OperationIntent {
            kind: OperationKind::Copy,
            sources: vec![FileReference {
                path: source.clone(),
                identity: identity(&source),
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: fixture.0.clone(),
                    identity: directory.identity(),
                },
                name: Some("legacy-output".into()),
            }),
        };
        drop(service);
        OperationStore::open(&root)
            .unwrap()
            .create([9; 16], legacy)
            .unwrap();
        let observer = OperationStore::open(&root).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RecoveryConsentAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::new(&app);
        install(&parent, Arc::new(Client::for_profile(&fixture.0, None)));
        parent.present();
        gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
        let popup = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some(TITLE))
            .unwrap();
        let recoveries = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.widget_name() == "jwm-files-operation-history-recover")
                .collect::<Vec<_>>()
        };
        until(|| recoveries().len() == 1);
        assert_eq!(recoveries()[0].label().as_deref(), Some("结束未发布操作"));
        let confirmation = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.is_visible() && dialog.title().as_deref() == Some(RECOVERY_TITLE)
                })
        };
        recoveries()[0].emit_clicked();
        until(|| confirmation().is_some());
        let dialog = confirmation().unwrap();
        assert!(
            descendants(dialog.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text().contains(&format!("#{}", before.id.0)))
        );
        assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
        dialog.response(gtk::ResponseType::Cancel);
        until(|| recoveries().len() == 1 && recoveries()[0].is_sensitive());
        assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
        recoveries()[0].emit_clicked();
        until(|| confirmation().is_some());
        let dialog = confirmation().unwrap();
        dialog.response(gtk::ResponseType::Accept);
        until(|| {
            observer
                .get(before.id)
                .unwrap()
                .is_some_and(|record| record.state.is_terminal())
        });
        let after = observer.get(before.id).unwrap().unwrap();
        assert_eq!(after.effect, jwm_file_ops::EffectState::NoChange);
        until(|| {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text() == "已结束未发布的操作。")
        });
        assert!(
            recoveries().is_empty(),
            "terminal and legacy records have no recovery action"
        );
        assert!(
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text().contains("已结束未发布"))
        );

        dialog.response(gtk::ResponseType::Accept);
        for _ in 0..32 {
            glib::MainContext::default().iteration(false);
        }
        assert_eq!(observer.get(before.id).unwrap(), Some(after));
        assert_eq!(fs::read(source).unwrap(), b"source remains intact");
        assert!(!fixture.0.join("output").exists());
        popup.close();
        parent.close();
    }

    #[test]
    #[ignore = "requires a private native display and isolated session bus"]
    fn native_history_restores_retained_move_source_only_after_consent() {
        use std::{ffi::OsStr, io::Write};
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![root.clone()];
            let mut next = root.first_child();
            while let Some(child) = next {
                next = child.next_sibling();
                widgets.extend(descendants(&child));
            }
            widgets
        }
        #[track_caller]
        fn until(mut ready: impl FnMut() -> bool) {
            let caller = std::panic::Location::caller();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                if Instant::now() >= deadline {
                    let labels = gtk::Window::list_toplevels()
                        .into_iter()
                        .flat_map(|widget| descendants(&widget))
                        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                        .map(|label| label.text().to_string())
                        .collect::<Vec<_>>();
                    panic!("retained-source consent timed out at {caller}; labels {labels:?}");
                }
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(4));
            }
        }
        fn identity(path: &Path) -> FileIdentity {
            let metadata = fs::symlink_metadata(path).unwrap();
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        gtk::init().unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-history-source-consent-{}-{stamp}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let origin = fixture.0.join("original-directory");
        let destination = fixture.0.join("destination");
        for path in [&origin, &destination] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let original = origin.join(OsString::from_vec(b"source-%\x80\n".to_vec()));
        let wrapper = origin.join(OsString::from_vec(
            b".jwm-files-move-retained-\x81".to_vec(),
        ));
        fs::DirBuilder::new().mode(0o700).create(&wrapper).unwrap();
        let hold = wrapper.join("item");
        fs::write(wrapper.join("unrelated"), b"unrelated wrapper entry").unwrap();
        fs::write(&original, b"retained source bytes").unwrap();
        let source_identity = identity(&original);
        let source_parent = DirectoryHandle::open(&origin).unwrap();
        let target_parent = DirectoryHandle::open(&destination).unwrap();
        let hold_parent = DirectoryHandle::open(&wrapper).unwrap();
        let copy_name = OsStr::new("destination-copy");
        let copy = destination.join(copy_name);
        let root = open_files_operation_state_root(Some(&fixture.0), None, true).unwrap();
        let service = OperationService::new(OperationStore::open(&root).unwrap());
        let result = service
            .execute_mutation_checkpointed(
                service.issue_request_key().unwrap(),
                OperationIntent {
                    kind: OperationKind::Move,
                    sources: vec![FileReference {
                        path: original.clone(),
                        identity: source_identity,
                    }],
                    destination: Some(Destination {
                        directory: FileReference {
                            path: destination.clone(),
                            identity: target_parent.identity(),
                        },
                        name: Some(copy_name.into()),
                    }),
                },
                "retained-source consent fixture",
                |checkpoint| {
                    let mut output = fs::File::create(&copy).unwrap();
                    output.write_all(b"retained source bytes").unwrap();
                    output.sync_all().unwrap();
                    target_parent.sync_entries().unwrap();
                    let output = NamespaceOutput {
                        name: copy_name.into(),
                        identity: identity(&copy),
                    };
                    checkpoint(MutationCheckpoint::MoveDestinationSynced(output.clone())).unwrap();
                    checkpoint(MutationCheckpoint::MoveRetirementBound {
                        source: FileReference {
                            path: hold.clone(),
                            identity: source_identity,
                        },
                        original_parent: source_parent.identity(),
                        hold_parent: hold_parent.identity(),
                    })
                    .unwrap();
                    fs::rename(&original, &hold).unwrap();
                    source_parent.sync_entries().unwrap();
                    hold_parent.sync_entries().unwrap();
                    (
                        MutationExecution {
                            value: (),
                            effect: MutationEffect::NeedsReview,
                            detail: "source retained before deletion".into(),
                        },
                        Some(output),
                    )
                },
            )
            .unwrap();
        assert!(result.record_error.is_none());
        let before = service.get(result.id).unwrap().unwrap();
        assert_eq!(before.state, OperationState::NeedsRecovery);
        let copy_identity = identity(&copy);
        let wrapper_identity = identity(&wrapper);
        drop(service);
        let observer = OperationStore::open_existing(&root).unwrap().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RetainedSourceConsentAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::new(&app);
        install(&parent, Arc::new(Client::for_profile(&fixture.0, None)));
        parent.present();
        gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
        let popup = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some(TITLE))
            .unwrap();
        let recoveries = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.widget_name() == "jwm-files-operation-history-recover")
                .collect::<Vec<_>>()
        };
        let confirmation = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.is_visible() && dialog.title().as_deref() == Some(RECOVERY_TITLE)
                })
        };
        until(|| recoveries().len() == 1);
        assert_eq!(recoveries()[0].label().as_deref(), Some("恢复保留的源"));
        // An occupant arriving after preview must block the approved rename.
        fs::write(&original, b"unrelated occupant after preview").unwrap();
        let occupant = identity(&original);
        recoveries()[0].emit_clicked();
        until(|| confirmation().is_some());
        let dialog = confirmation().unwrap();
        let description = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
            .unwrap()
            .text();
        assert!(description.contains(&display_path(original.as_os_str())));
        assert!(description.contains(&display_path(hold.as_os_str())));
        assert!(description.contains("目标副本保留"));
        assert_eq!(identity(&hold), source_identity);
        assert_eq!(observer.get(result.id).unwrap(), Some(before.clone()));
        dialog.response(gtk::ResponseType::Accept);
        until(|| {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| {
                    label.widget_name() == "jwm-files-operation-history-status"
                        && label.text().starts_with("恢复未确认完成。")
                })
        });
        assert_eq!(identity(&original), occupant);
        assert_eq!(
            fs::read(&original).unwrap(),
            b"unrelated occupant after preview"
        );
        assert_eq!(identity(&hold), source_identity);
        assert_eq!(identity(&copy), copy_identity);
        assert_eq!(observer.get(result.id).unwrap(), Some(before));
        fs::remove_file(&original).unwrap();
        let refresh = descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.label().as_deref() == Some("返回首页并刷新"))
            .unwrap();
        let old_recovery = recoveries().into_iter().next();
        refresh.emit_clicked();
        until(|| {
            let fresh = recoveries();
            refresh.is_sensitive()
                && fresh.len() == 1
                && fresh[0].is_sensitive()
                && old_recovery.as_ref() != fresh.first()
        });
        recoveries()[0].emit_clicked();
        until(|| confirmation().is_some());
        let dialog = confirmation().unwrap();
        dialog.response(gtk::ResponseType::Accept);
        until(|| {
            observer.get(result.id).unwrap().is_some_and(|record| {
                record.recovery_resolution == Some(RecoveryResolution::SourceRestored)
            })
        });
        until(|| {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| {
                    label
                        .text()
                        .contains(&format!("#{} · 移动 · 已恢复源", result.id.0))
                })
        });
        assert_eq!(identity(&original), source_identity);
        assert_eq!(fs::read(&original).unwrap(), b"retained source bytes");
        assert!(!hold.exists());
        assert_eq!(identity(&copy), copy_identity);
        assert_eq!(fs::read(&copy).unwrap(), b"retained source bytes");
        assert_eq!(identity(&wrapper), wrapper_identity);
        assert_eq!(
            fs::read(wrapper.join("unrelated")).unwrap(),
            b"unrelated wrapper entry"
        );
        assert!(recoveries().is_empty());
        let after = observer.get(result.id).unwrap();
        dialog.response(gtk::ResponseType::Accept);
        for _ in 0..32 {
            glib::MainContext::default().iteration(false);
        }
        assert_eq!(observer.get(result.id).unwrap(), after);
        popup.close();
        parent.close();
    }

    #[test]
    #[ignore = "requires a private native display and isolated session bus"]
    fn native_history_rename_undo_redo_preserves_lineage_and_consent() {
        use jwm_file_core::{CopyObservation, NamespaceObservation};
        use jwm_file_ops::NamespaceReversalEvidence;
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![root.clone()];
            let mut next = root.first_child();
            while let Some(child) = next {
                next = child.next_sibling();
                widgets.extend(descendants(&child));
            }
            widgets
        }
        #[track_caller]
        fn until(mut ready: impl FnMut() -> bool) {
            let caller = std::panic::Location::caller();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                if Instant::now() >= deadline {
                    let labels = gtk::Window::list_toplevels()
                        .into_iter()
                        .flat_map(|widget| descendants(&widget))
                        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                        .map(|label| label.text().to_string())
                        .collect::<Vec<_>>();
                    panic!("reversal consent timed out at {caller}; labels {labels:?}");
                }
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(4));
            }
        }
        fn identity(path: &Path) -> FileIdentity {
            let metadata = fs::symlink_metadata(path).unwrap();
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        gtk::init().unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-history-reversal-{}-{stamp}",
            std::process::id()
        )));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let directory_path = fixture.0.join(OsString::from_vec(b"names-%\x80".to_vec()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory_path)
            .unwrap();
        let old = directory_path.join("before.txt");
        let new = directory_path.join("after.txt");
        fs::write(&old, b"same inode through undo and redo").unwrap();
        let pin = fs::File::open(&old).unwrap();
        pin.sync_all().unwrap();
        let original_identity = identity(&old);
        let directory = DirectoryHandle::open(&directory_path).unwrap();
        let root = open_files_operation_state_root(Some(&fixture.0), None, true).unwrap();
        let service = OperationService::new(OperationStore::open(&root).unwrap());
        let forward = service
            .execute_mutation_reversible(
                service.issue_request_key().unwrap(),
                OperationIntent {
                    kind: OperationKind::Rename,
                    sources: vec![FileReference {
                        path: old.clone(),
                        identity: original_identity,
                    }],
                    destination: Some(Destination {
                        directory: FileReference {
                            path: directory_path.clone(),
                            identity: directory.identity(),
                        },
                        name: Some("after.txt".into()),
                    }),
                },
                "durable forward rename fixture",
                |checkpoint| {
                    let output = NamespaceOutput {
                        name: "after.txt".into(),
                        identity: original_identity,
                    };
                    checkpoint(MutationCheckpoint::PublicationCandidate(output.clone())).unwrap();
                    fs::rename(&old, &new).unwrap();
                    directory.sync_entries().unwrap();
                    let metadata = pin.metadata().unwrap();
                    let proof = NamespaceReversalEvidence {
                        original_parent: directory.identity(),
                        output: NamespaceObservation {
                            metadata: CopyObservation {
                                file: original_identity,
                                size: metadata.size(),
                                mtime_seconds: metadata.mtime(),
                                mtime_nanos: metadata.mtime_nsec().try_into().unwrap(),
                                ctime_seconds: metadata.ctime(),
                                ctime_nanos: metadata.ctime_nsec().try_into().unwrap(),
                            },
                            mode: metadata.mode(),
                            uid: metadata.uid(),
                            gid: metadata.gid(),
                            links: metadata.nlink(),
                        },
                    };
                    (
                        MutationExecution {
                            value: (),
                            effect: MutationEffect::Completed,
                            detail: "forward rename synced".into(),
                        },
                        Some(output),
                        Some(proof),
                    )
                },
            )
            .unwrap();
        assert!(forward.record_error.is_none());
        drop(service);
        let observer = OperationStore::open_existing(&root).unwrap().unwrap();
        let client = Arc::new(Client::for_profile(&fixture.0, None));
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ReversalConsentAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::new(&app);
        install(&parent, client.clone());
        parent.present();
        gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
        let popup = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some(TITLE))
            .unwrap();
        let actions = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.widget_name() == "jwm-files-operation-history-reversal")
                .collect::<Vec<_>>()
        };
        let status = descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.widget_name() == "jwm-files-operation-history-status")
            .unwrap();
        let refresh = descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.label().as_deref() == Some("返回首页并刷新"))
            .unwrap();
        let confirmation = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.is_visible() && dialog.title().as_deref() == Some(REVERSAL_TITLE)
                })
        };
        let choose = |title: &str, from: &Path, to: &Path| {
            until(|| {
                refresh.is_sensitive()
                    && actions().len() == 1
                    && actions()[0].is_sensitive()
                    && actions()[0].label().as_deref() == Some(title)
            });
            actions()[0].emit_clicked();
            until(|| confirmation().is_some());
            let dialog = confirmation().unwrap();
            let description = descendants(dialog.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .find(|label| label.widget_name() == "jwm-files-operation-reversal-description")
                .unwrap()
                .text();
            assert!(description.contains(&display_path(from.as_os_str())));
            assert!(description.contains(&display_path(to.as_os_str())));
            assert!(description.contains(&format!("#{}", forward.id.0)));
            dialog
        };
        let before = observer.list(OperationId(0), 100).unwrap();
        let dialog = choose("撤销此操作", &new, &old);
        dialog.response(gtk::ResponseType::Cancel);
        until(|| refresh.is_sensitive() && status.text() == "撤销已取消。");
        assert_eq!(observer.list(OperationId(0), 100).unwrap(), before);
        assert_eq!(identity(&new), original_identity);
        assert!(!old.exists());
        // A new occupant after the displayed plan must prevent the inverse rename.
        let dialog = choose("撤销此操作", &new, &old);
        fs::write(&old, b"unrelated occupant").unwrap();
        let occupied = identity(&old);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text().starts_with("撤销未确认完成。"));
        assert_eq!(identity(&old), occupied);
        assert_eq!(fs::read(&old).unwrap(), b"unrelated occupant");
        assert_eq!(identity(&new), original_identity);
        fs::remove_file(&old).unwrap();
        let stale_button = actions().into_iter().next();
        refresh.emit_clicked();
        until(|| {
            refresh.is_sensitive()
                && actions().len() == 1
                && stale_button.as_ref() != actions().first()
        });
        let dialog = choose("撤销此操作", &new, &old);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text() == "已撤销此操作。");
        assert_eq!(identity(&old), original_identity);
        assert!(!new.exists());
        let undone = observer
            .list(OperationId(0), 100)
            .unwrap()
            .into_iter()
            .find(|record| {
                record.state == OperationState::Completed
                    && record.reversal_link.is_some_and(|link| {
                        link.root == forward.id && link.direction == ReversalDirection::Undo
                    })
            })
            .unwrap();
        assert_eq!(undone.reversal_link.unwrap().previous, forward.id);
        assert!(
            client.prepare_reversal(undone.id).unwrap().is_none(),
            "a lineage child cannot become a new root"
        );
        // A second actor changes the head while this Redo consent remains open.
        let dialog = choose("重做此操作", &old, &new);
        let external = client.prepare_reversal(forward.id).unwrap().unwrap();
        let external_client = client.clone();
        let applied = thread::spawn(move || external_client.apply_reversal(external))
            .join()
            .unwrap()
            .unwrap();
        assert!(matches!(applied, ReversalApplied::Redone));
        assert_eq!(identity(&new), original_identity);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text().starts_with("重做未确认完成。"));
        assert_eq!(identity(&new), original_identity);
        assert!(!old.exists());
        let dialog = choose("撤销此操作", &new, &old);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text() == "已撤销此操作。");
        let dialog = choose("重做此操作", &old, &new);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text() == "已重做此操作。");
        assert_eq!(identity(&new), original_identity);
        assert_eq!(fs::read(&new).unwrap(), b"same inode through undo and redo");
        assert!(!old.exists());
        let all = observer.list(OperationId(0), 100).unwrap();
        let chain = all
            .iter()
            .filter(|record| {
                record.state == OperationState::Completed && record.reversal_link.is_some()
            })
            .collect::<Vec<_>>();
        assert_eq!(chain.len(), 4);
        let mut previous = forward.id;
        for (record, direction) in chain.iter().zip([
            ReversalDirection::Undo,
            ReversalDirection::Redo,
            ReversalDirection::Undo,
            ReversalDirection::Redo,
        ]) {
            let link = record.reversal_link.unwrap();
            assert_eq!(
                (link.root, link.previous, link.direction),
                (forward.id, previous, direction)
            );
            previous = record.id;
        }
        let lineages = descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .filter(|label| label.widget_name() == "jwm-files-operation-history-lineage")
            .collect::<Vec<_>>();
        assert_eq!(lineages.len(), 4);
        assert!(
            lineages
                .iter()
                .all(|label| label.text().contains(&format!("操作链 #{}", forward.id.0)))
        );
        assert_eq!(
            actions().len(),
            1,
            "only the root exposes a direction action"
        );
        let after = observer.list(OperationId(0), 100).unwrap();
        dialog.response(gtk::ResponseType::Accept);
        for _ in 0..32 {
            glib::MainContext::default().iteration(false);
        }
        assert_eq!(observer.list(OperationId(0), 100).unwrap(), after);

        // Stop the final transition after the real rename and synced witness.
        let journal = jwm_file_ops::canonical_journal_parent(&root)
            .unwrap()
            .join("jwm-files-operations-v1/operations.sqlite3");
        let faults = rusqlite::Connection::open(journal).unwrap();
        faults
            .execute_batch(
                "CREATE TRIGGER stop_reversal_receipt BEFORE UPDATE OF state ON operations
             WHEN new.state=4 AND new.id IN (SELECT operation_id FROM namespace_reversal_link)
             BEGIN SELECT RAISE(ABORT,'native synced reversal fixture'); END",
            )
            .unwrap();
        let dialog = choose("撤销此操作", &new, &old);
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text().contains("结果需要核对"));
        let pending = observer.list(OperationId(0), 100).unwrap().pop().unwrap();
        assert_eq!(pending.state, OperationState::Committing);
        assert!(pending.reversal_synced.is_some());
        assert!(actions().is_empty());
        assert_eq!(identity(&old), original_identity);
        assert!(!new.exists());
        faults
            .execute_batch("DROP TRIGGER stop_reversal_receipt")
            .unwrap();

        let recovery = || {
            until(|| refresh.is_sensitive());
            let button = descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .find(|button| button.label().as_deref() == Some("补记已同步的反向操作"))
                .unwrap();
            button.emit_clicked();
            let dialog = || {
                gtk::Window::list_toplevels()
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
                    .find(|dialog| {
                        dialog.is_visible() && dialog.title().as_deref() == Some(RECOVERY_TITLE)
                    })
            };
            until(|| dialog().is_some());
            let dialog = dialog().unwrap();
            let description = descendants(dialog.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
                .unwrap()
                .text();
            assert!(description.contains(&display_path(new.as_os_str())));
            assert!(description.contains(&display_path(old.as_os_str())));
            dialog
        };
        let dialog = recovery();
        dialog.response(gtk::ResponseType::Cancel);
        until(|| refresh.is_sensitive() && status.text() == "恢复已取消。");
        assert_eq!(observer.get(pending.id).unwrap(), Some(pending.clone()));

        let moved = fixture.0.join("directory-temporarily-unavailable");
        fs::rename(&directory_path, &moved).unwrap();
        let dialog = recovery();
        dialog.response(gtk::ResponseType::Accept);
        until(|| refresh.is_sensitive() && status.text() == "已补记反向操作的完成状态。");
        assert_eq!(identity(&moved.join("before.txt")), original_identity);
        assert!(!directory_path.exists());
        let finished = observer.get(pending.id).unwrap().unwrap();
        assert_eq!(finished.state, OperationState::Completed);
        assert_eq!(finished.reversal_evidence, pending.reversal_synced);
        assert_eq!(finished.reversal_link, pending.reversal_link);
        assert_eq!(actions()[0].label().as_deref(), Some("重做此操作"));
        popup.close();
        parent.close();
    }
}
