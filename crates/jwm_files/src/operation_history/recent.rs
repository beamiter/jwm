//! Route the file window's Undo and Redo actions through persistent history.
use super::{HistoryAction, confirm_plan};
use crate::{copy_operations::Client, copy_ui};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_ops::{RecentReversal, ReversalDirection};
use std::{cell::Cell, rc::Rc, sync::Arc, thread};

pub(crate) fn install_recent(
    window: &gtk::ApplicationWindow,
    status: &gtk::Label,
    client: Arc<Client>,
    busy: Rc<Cell<bool>>,
) {
    for (name, direction, title) in [
        ("undo", ReversalDirection::Undo, "撤销"),
        ("redo", ReversalDirection::Redo, "重做"),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let window_ref = window.downgrade();
        let status = status.downgrade();
        let client = client.clone();
        let busy = busy.clone();
        action.connect_activate(move |_, _| {
            if busy.replace(true) {
                notice(&status, "已有撤销或重做正在处理。");
                return;
            }
            let guard = Busy(busy.clone());
            let (window, status, client) = (window_ref.clone(), status.clone(), client.clone());
            glib::spawn_future_local(async move {
                let reader = client.clone();
                let prepared = worker(move || reader.prepare_recent_reversal(direction)).await;
                let Some(window) = window.upgrade().filter(|window| window.is_visible()) else {
                    return;
                };
                let plan = match prepared {
                    Ok(RecentReversal::Available(plan)) => HistoryAction::Reversal(plan),
                    Ok(RecentReversal::Empty) => {
                        notice(&status, &format!("没有可{title}的文件操作。"));
                        return;
                    }
                    Ok(RecentReversal::Unavailable) => {
                        notice(
                            &status,
                            &format!("最近的操作暂无法{title}，请查看文件操作记录。"),
                        );
                        return;
                    }
                    Err(error) => {
                        notice(&status, &format!("无法查询可{title}的文件操作。{error}"));
                        return;
                    }
                };
                let parent = window.downgrade();
                confirm_plan(window.upcast_ref(), plan, move |plan| {
                    let Some(plan) = plan else {
                        notice(&status, &format!("{title}已取消。"));
                        return;
                    };
                    let hold = parent
                        .upgrade()
                        .and_then(|window| window.application())
                        .map(|app| app.hold());
                    notice(&status, &format!("正在{title}文件操作…"));
                    glib::spawn_future_local(async move {
                        let result = worker(move || plan.apply(&client, None)).await;
                        drop(hold);
                        drop(guard);
                        let message = result.unwrap_or_else(|error| {
                            format!("{title}未确认完成。{error} 请查看文件操作记录。")
                        });
                        notice(&status, &message);
                    });
                });
            });
        });
        window.add_action(&action);
    }
}

struct Busy(Rc<Cell<bool>>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn notice(status: &glib::WeakRef<gtk::Label>, text: &str) {
    if let Some(status) = status.upgrade() {
        copy_ui::notice(&status, text);
    }
}

async fn worker<T: Send + 'static>(
    run: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = futures_channel::oneshot::channel();
    thread::Builder::new()
        .name("jwm-files-recent-reversal".into())
        .spawn(move || {
            let _ = send.send(run());
        })
        .map_err(|error| format!("无法启动任务。{error}"))?;
    receive.await.map_err(|_| "任务未返回结果。".to_owned())?
}
