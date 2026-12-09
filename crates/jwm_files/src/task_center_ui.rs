//! Unified Activity / Task Center popover combining live transfer status,
//! quick Undo/Redo, and recent persistent operation history.
use crate::{Shared, browser_chrome};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_ops::{OperationId, OperationKind, OperationState};
use std::rc::Rc;

fn kind_label(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::Copy => "复制文件",
        OperationKind::Move => "移动",
        OperationKind::Delete => "删除",
        OperationKind::Trash => "移到回收站",
        OperationKind::Restore => "从回收站恢复",
        OperationKind::Rename => "重命名",
        OperationKind::CreateDirectory => "新建文件夹",
        OperationKind::SetPermissions => "修改权限",
        OperationKind::CreateFile => "新建文件",
        OperationKind::CreateSymlink => "新建符号链接",
        OperationKind::CompressArchive => "压缩归档",
        OperationKind::ExtractArchive => "解压归档",
        OperationKind::CopyTree => "复制文件夹",
        OperationKind::CopySymlink => "复制符号链接",
        OperationKind::Duplicate => "创建副本",
        OperationKind::CopyWithRecord => "托管复制",
        OperationKind::BatchRename => "批量重命名",
    }
}

fn state_label(state: OperationState) -> &'static str {
    match state {
        OperationState::Created => "已创建",
        OperationState::Prepared => "已准备",
        OperationState::Running => "进行中",
        OperationState::Committing => "提交中",
        OperationState::Completed => "已完成",
        OperationState::Failed => "失败",
        OperationState::Cancelled => "已取消",
        OperationState::NeedsRecovery => "待恢复",
    }
}

pub(super) struct TaskCenter {
    button: gtk::MenuButton,
    status_badge: gtk::Label,
    active_card: gtk::Box,
    active_title: gtk::Label,
    active_detail: gtk::Label,
    recent_list: gtk::Box,
    state: std::rc::Weak<std::cell::RefCell<crate::Browser>>,
}

impl TaskCenter {
    pub(super) fn install(button: &gtk::MenuButton, state: &Shared) -> Rc<Self> {
        let popover = gtk::Popover::new();
        popover.set_widget_name("jwm-files-task-center-popover");

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("jwm-task-center");

        // Header row
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::new(Some("任务与操作中心"));
        title.add_css_class("heading");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        let status_badge = gtk::Label::new(Some("空闲"));
        status_badge.set_widget_name("jwm-files-task-center-status");
        status_badge.add_css_class("jwm-disk-space");
        header.append(&title);
        header.append(&status_badge);
        root.append(&header);

        // Active transfer card (visible only while a mutation/transfer runs)
        let active_card = gtk::Box::new(gtk::Orientation::Vertical, 4);
        active_card.add_css_class("jwm-task-card");
        active_card.set_visible(false);
        let active_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let active_title = gtk::Label::new(None);
        active_title.set_xalign(0.0);
        active_title.set_hexpand(true);
        active_title.add_css_class("heading");
        let cancel_btn = gtk::Button::with_label("取消");
        cancel_btn.add_css_class("destructive-action");
        cancel_btn.set_action_name(Some("win.cancel-file-copy"));
        active_row.append(&active_title);
        active_row.append(&cancel_btn);
        let active_detail = gtk::Label::new(None);
        active_detail.add_css_class("dim-label");
        active_detail.set_xalign(0.0);
        active_detail.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        active_card.append(&active_row);
        active_card.append(&active_detail);
        root.append(&active_card);

        // Quick Undo / Redo bar
        let undo_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let undo = gtk::Button::with_label("撤销（Ctrl+Z）");
        undo.set_hexpand(true);
        undo.set_action_name(Some("win.undo"));
        let redo = gtk::Button::with_label("重做（Ctrl+Shift+Z）");
        redo.set_hexpand(true);
        redo.set_action_name(Some("win.redo"));
        undo_bar.append(&undo);
        undo_bar.append(&redo);
        root.append(&undo_bar);

        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let recent_heading = gtk::Label::new(Some("最近操作记录"));
        recent_heading.add_css_class("jwm-section-title");
        recent_heading.set_xalign(0.0);
        root.append(&recent_heading);

        let recent_list = gtk::Box::new(gtk::Orientation::Vertical, 3);
        recent_list.set_widget_name("jwm-files-task-center-recent");
        root.append(&recent_list);

        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        // Footer quick links to full dialogs
        let links = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for (label, action) in [
            ("全部记录", "win.operation-history"),
            ("复制记录", "win.copy-journal"),
            ("批量结果", "win.batch-copy-result"),
        ] {
            let btn = gtk::Button::with_label(label);
            btn.add_css_class("flat");
            btn.set_hexpand(true);
            btn.set_action_name(Some(action));
            let pop = popover.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
            });
            links.append(&btn);
        }
        root.append(&links);

        for btn in [&undo, &redo] {
            let pop = popover.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
            });
        }

        popover.set_child(Some(&root));
        button.set_popover(Some(&popover));

        let center = Rc::new(Self {
            button: button.clone(),
            status_badge,
            active_card,
            active_title,
            active_detail,
            recent_list,
            state: Rc::downgrade(state),
        });

        popover.connect_show({
            let weak = Rc::downgrade(&center);
            move |_| {
                if let Some(center) = weak.upgrade() {
                    center.refresh();
                }
            }
        });

        center
    }

    pub(super) fn sync_activity(&self, active_operation: Option<(&str, &str)>, queued: usize) {
        if let Some((op, detail)) = active_operation {
            self.button.add_css_class("jwm-task-badge-active");
            let badge = if queued > 0 {
                format!("进行中 · 队列 {queued}")
            } else {
                "进行中".into()
            };
            self.status_badge.set_text(&badge);
            self.active_title.set_text(op);
            self.active_detail.set_text(detail);
            self.active_card.set_visible(true);
            browser_chrome::accessible_text(&self.button, "任务与操作中心（进行中）", Some(op));
        } else {
            self.button.remove_css_class("jwm-task-badge-active");
            self.status_badge.set_text("空闲");
            self.active_card.set_visible(false);
            browser_chrome::accessible_text(
                &self.button,
                "任务与操作中心",
                Some("查看传输进度、撤销/重做与最近记录"),
            );
        }
    }

    fn refresh(self: &Rc<Self>) {
        let Some(state_rc) = self.state.upgrade() else {
            return;
        };
        let (active_info, queued, client) = {
            let browser = state_rc.borrow();
            let active = browser.mutation.as_ref().map(|m| {
                let detail = m
                    .copy
                    .as_ref()
                    .map(|t| t.detail.clone())
                    .unwrap_or_else(|| "正在执行文件操作…".into());
                (m.operation.to_string(), detail)
            });
            let queued = browser.transfer_queue.queued_count();
            (active, queued, browser.copy_operations.clone())
        };
        match active_info {
            Some((op, detail)) => self.sync_activity(Some((&op, &detail)), queued),
            None => self.sync_activity(None, 0),
        }

        while let Some(child) = self.recent_list.first_child() {
            self.recent_list.remove(&child);
        }
        let loading = gtk::Label::new(Some("正在读取最近记录…"));
        loading.add_css_class("dim-label");
        loading.set_xalign(0.0);
        self.recent_list.append(&loading);

        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let fetched =
                gio::spawn_blocking(move || client.records(OperationId(0), 5, false)).await;
            let Some(center) = weak.upgrade() else {
                return;
            };
            while let Some(child) = center.recent_list.first_child() {
                center.recent_list.remove(&child);
            }
            let Ok(Ok(records)) = fetched else {
                let err = gtk::Label::new(Some("暂无可用操作记录"));
                err.add_css_class("dim-label");
                err.set_xalign(0.0);
                center.recent_list.append(&err);
                return;
            };
            if records.is_empty() {
                let empty = gtk::Label::new(Some("暂无最近操作记录"));
                empty.add_css_class("dim-label");
                empty.set_xalign(0.0);
                center.recent_list.append(&empty);
                return;
            }
            for rec in records {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row.add_css_class("jwm-task-row");
                let left = gtk::Box::new(gtk::Orientation::Vertical, 1);
                left.set_hexpand(true);
                let title = gtk::Label::new(Some(&format!(
                    "#{} · {}",
                    rec.id.0,
                    kind_label(rec.intent.kind)
                )));
                title.set_xalign(0.0);
                title.set_ellipsize(gtk::pango::EllipsizeMode::End);
                left.append(&title);
                if !rec.detail.is_empty() {
                    let sub = gtk::Label::new(Some(&rec.detail));
                    sub.add_css_class("dim-label");
                    sub.set_xalign(0.0);
                    sub.set_max_width_chars(32);
                    sub.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    left.append(&sub);
                }
                let badge = gtk::Label::new(Some(state_label(rec.state)));
                badge.add_css_class("jwm-disk-space");
                badge.set_valign(gtk::Align::Center);
                row.append(&left);
                row.append(&badge);
                center.recent_list.append(&row);
            }
        });
    }
}
