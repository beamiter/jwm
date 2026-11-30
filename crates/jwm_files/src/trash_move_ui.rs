//! Confirmed move to the source volume's Trash from the primary file pane.
use crate::{
    MutationOutcome, MutationWork, Shared, SignalOnDrop,
    batch_copy_result::{BatchCopyReport, BatchStatus},
    copy_ui,
    selection::{self, ObservedSelection},
    trash_ui,
    trash_undo_ui::UndoBatch,
};
use gtk::{gio, glib, prelude::*};
use gtk4 as gtk;
use jwm_file_core::{
    CopyProgress, HomeTrashWriteError, HomeTrashWriteOutcome, RegularMoveSource, TrashLocation,
    trash_item_at_with_undo,
};
use std::{
    cell::Cell,
    io::ErrorKind,
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
};

pub(super) const OPERATION: &str = "移到回收站";
pub(super) const TITLE: &str = "JWM Files · Move to Trash";

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("move-to-home-trash", None);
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
        let picked = {
            let mut browser = state.borrow_mut();
            if browser.mutation.is_some() || browser.dialog_open || browser.pending.is_some() {
                copy_ui::notice(&status, "请等当前文件操作或目录加载完成。");
                return;
            }
            let picked = match selection::observe(&browser, &selection) {
                Ok(picked) => picked,
                Err(error) => {
                    copy_ui::notice(&status, &error);
                    return;
                }
            };
            if let Some(activation) = browser.activation.take() {
                activation.cancel.cancel();
            }
            browser.dialog_open = true;
            picked
        };
        let dialog = gtk::Dialog::builder()
            .title(TITLE)
            .transient_for(&window)
            .modal(true)
            .destroy_with_parent(true)
            .build();
        let cancel = dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button(OPERATION, gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Cancel);
        let title = gtk::Label::new(Some(&format!(
            "将 {} 个项目移入来源所在卷的回收站。",
            picked.rows.len()
        )));
        title.set_wrap(true);
        title.set_margin_top(12);
        dialog.content_area().append(&title);
        let paths = picked
            .rows
            .iter()
            .map(|row| trash_ui::display_path(picked.path.join(&row.name).as_os_str()))
            .collect::<Vec<_>>()
            .join("\n");
        let text = gtk::Label::new(Some(&paths));
        text.set_selectable(true);
        text.set_wrap(true);
        text.set_xalign(0.0);
        text.set_margin_start(16);
        text.set_margin_end(16);
        text.set_margin_top(12);
        text.set_margin_bottom(12);
        dialog.content_area().append(
            &gtk::ScrolledWindow::builder()
                .min_content_width(400)
                .max_content_height(250)
                .propagate_natural_height(true)
                .child(&text)
                .build(),
        );
        // A response ends the operation even when a caller still holds a
        // widget reference. A later destroy signal must not clear a newer dialog.
        let released = Rc::new(Cell::new(false));
        let release = {
            let state = state.clone();
            move || {
                if released.replace(true) {
                    return false;
                }
                let mut browser = state.borrow_mut();
                browser.dialog_open = false;
                browser.wake.signal();
                true
            }
        };
        dialog.connect_destroy({
            let release = release.clone();
            move |_| {
                release();
            }
        });
        dialog.connect_response({
            let (state, status) = (state.clone(), status.clone());
            move |dialog, response| {
                if !release() {
                    return;
                }
                dialog.destroy();
                if response == gtk::ResponseType::Accept {
                    dispatch(&state, &status, &picked);
                }
            }
        });
        dialog.present();
        cancel.grab_focus();
    });
    window.add_action(&action);
}

fn dispatch(state: &Shared, status: &gtk::Label, picked: &ObservedSelection) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some()
        || browser.pending.is_some()
        || browser.path() != &picked.path
        || browser
            .parent
            .as_ref()
            .is_none_or(|parent| !Arc::ptr_eq(parent, &picked.parent))
    {
        copy_ui::notice(status, "目录已变化，未移动文件。");
        return;
    }
    let data_home = glib::user_data_dir();
    let current = picked.clone();
    let display = if let [row] = picked.rows.as_slice() {
        trash_ui::display_path(picked.path.join(&row.name).as_os_str())
    } else {
        format!("{} 个项目", picked.rows.len())
    };
    let wake = browser.wake.clone();
    let transfer = crate::transfer_progress::Transfer::new(wake.clone(), display.clone());
    let (on_worker, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let (send, reply) = mpsc::sync_channel(1);
    match thread::Builder::new()
        .name("jwm-file-trash".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            let result = glib::DateTime::now_local()
                .and_then(|date| date.format("%Y-%m-%dT%H:%M:%S"))
                .map_err(|_| "无法取得本地时间，未移动文件。".to_owned())
                .and_then(|date| {
                    let location = TrashLocation::resolve_for_directory(
                        &data_home,
                        &current.path,
                        &current.parent,
                        &on_worker,
                    )
                    .map_err(|cause| error_message(HomeTrashWriteError::Refused(cause)))?;
                    let move_row = |row: &selection::ObservedRow| {
                        trash_item_at_with_undo(
                            &location,
                            RegularMoveSource {
                                parent: &current.parent,
                                displayed_parent: &current.path,
                                name: &row.name,
                                identity: row.identity,
                            },
                            row.kind,
                            date.as_str(),
                            &on_worker,
                        )
                    };
                    if let [row] = current.rows.as_slice() {
                        progress.update(CopyProgress::Finalizing);
                        return move_row(row)
                            .map(|(outcome, receipt)| MutationOutcome::TrashMove {
                                undo: UndoBatch::new(&current, receipt.into_iter().collect()),
                                unverified: match outcome {
                                    HomeTrashWriteOutcome::Moved { .. } => None,
                                    HomeTrashWriteOutcome::MovedUnverified { storage_key } => {
                                        Some(storage_key)
                                    }
                                },
                            })
                            .map_err(error_message);
                    }
                    let mut stop = false;
                    let mut undo = Vec::new();
                    let count = current.rows.len();
                    let items = current.rows.iter().enumerate().map(|(index, row)| {
                        let result = if stop || on_worker.check().is_err() {
                            BatchStatus::NotStarted
                        } else {
                            progress.update_item(index, count, CopyProgress::Finalizing);
                            match move_row(row) {
                                Ok((HomeTrashWriteOutcome::Moved { .. }, receipt)) => {
                                    undo.extend(receipt);
                                    BatchStatus::Published
                                }
                                Ok((HomeTrashWriteOutcome::MovedUnverified { storage_key }, _)) => {
                                    BatchStatus::Uncertain(format!(
                                        "已执行移动，但无法核实回收站项目 {}。请检查两处。",
                                        trash_ui::display_path(&storage_key)
                                    ))
                                }
                                Err(HomeTrashWriteError::Refused(error))
                                    if error.kind() == ErrorKind::Interrupted =>
                                {
                                    BatchStatus::Cancelled
                                }
                                Err(error @ HomeTrashWriteError::SidecarMayRemain { .. }) => {
                                    BatchStatus::Uncertain(error_message(error))
                                }
                                Err(error) => BatchStatus::Failed(error_message(error)),
                            }
                        };
                        stop = stop
                            || matches!(result, BatchStatus::Cancelled | BatchStatus::Uncertain(_));
                        (row.name.clone(), result)
                    });
                    let report =
                        BatchCopyReport::from_operations(location.root(), OPERATION, items);
                    Ok(MutationOutcome::TrashBatch {
                        report,
                        undo: UndoBatch::new(&current, undo),
                    })
                });
            let _ = send.send(result);
        }) {
        Ok(_) => {
            browser.mutation = Some(MutationWork {
                directory_identity: picked.parent.identity(),
                path: picked.path.clone(),
                operation: OPERATION,
                reply,
                copy: Some(transfer),
            });
            copy_ui::notice(status, &format!("正在移到回收站：{display}"));
        }
        Err(error) => copy_ui::notice(status, &format!("无法开始移到回收站：{error}")),
    }
}

fn error_message(error: HomeTrashWriteError) -> String {
    match error {
        HomeTrashWriteError::Refused(cause) if cause.kind() == ErrorKind::CrossesDevices => {
            "来源卷或回收站的挂载位置已变化，未移动文件。".into()
        }
        HomeTrashWriteError::Refused(cause) if cause.kind() == ErrorKind::NotFound => {
            "来源目录或回收站位置已不存在，未移动文件。".into()
        }
        HomeTrashWriteError::Refused(cause) if cause.kind() == ErrorKind::PermissionDenied => {
            "源目录或回收站权限不符合要求，未移动文件。".into()
        }
        HomeTrashWriteError::Refused(cause) if cause.kind() == ErrorKind::Interrupted => {
            "已取消，未移动文件。".into()
        }
        HomeTrashWriteError::Refused(cause) => format!("未能移到回收站：{cause}"),
        HomeTrashWriteError::SidecarMayRemain { storage_key, cause } => {
            let name = trash_ui::display_path(&storage_key);
            format!("未移动文件，但回收站可能保留记录 {name}。请检查，勿直接重试。{cause}")
        }
    }
}
