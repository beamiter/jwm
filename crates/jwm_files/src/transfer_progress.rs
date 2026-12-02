use crate::wake::Wake;
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{Cancellation, CopyProgress};
use jwm_file_ops::CancellationOrigin;
use std::{
    cell::Cell,
    mem::discriminant,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Snapshot {
    item: Option<(usize, usize)>,
    phase: CopyProgress,
}

struct Published {
    latest: Snapshot,
    notified_at: Instant,
    cancellation_origin: Option<CancellationOrigin>,
}

pub(super) struct Transfer {
    pub(super) cancel: Cancellation,
    pub(super) detail: String,
    pub(super) progress: Progress,
}

impl Transfer {
    pub(super) fn new(wake: Wake, detail: String) -> Self {
        let progress = Progress {
            published: Arc::new(Mutex::new(Published {
                latest: Snapshot {
                    item: None,
                    phase: CopyProgress::Preparing,
                },
                notified_at: Instant::now(),
                cancellation_origin: None,
            })),
            wake,
        };
        progress.wake.signal();
        Self {
            cancel: Cancellation::default(),
            detail,
            progress,
        }
    }

    pub(super) fn request_cancel(&self, origin: CancellationOrigin) {
        self.progress
            .published
            .lock()
            .expect("transfer progress poisoned")
            .cancellation_origin
            .get_or_insert(origin);
        self.cancel.cancel();
    }
}

#[derive(Clone)]
pub(super) struct Progress {
    published: Arc<Mutex<Published>>,
    wake: Wake,
}

impl Progress {
    pub(super) fn cancellation_origin(&self) -> CancellationOrigin {
        self.published
            .lock()
            .expect("transfer progress poisoned")
            .cancellation_origin
            .unwrap_or(CancellationOrigin::System)
    }

    pub(super) fn update(&self, phase: CopyProgress) {
        self.publish(Snapshot { item: None, phase });
    }

    // Worker APIs count items from zero; the status bar starts at item one.
    pub(super) fn update_item(&self, index: usize, count: usize, phase: CopyProgress) {
        self.publish(Snapshot {
            item: Some((index + 1, count)),
            phase,
        });
    }

    fn publish(&self, snapshot: Snapshot) {
        const FRAME_INTERVAL: Duration = Duration::from_millis(80);
        let mut state = self.published.lock().expect("transfer progress poisoned");
        let phase_changed = state.latest.item != snapshot.item
            || discriminant(&state.latest.phase) != discriminant(&snapshot.phase);
        let changed = state.latest != snapshot;
        state.latest = snapshot;
        if phase_changed || (changed && state.notified_at.elapsed() >= FRAME_INTERVAL) {
            state.notified_at = Instant::now();
            drop(state);
            self.wake.signal();
        }
    }

    fn latest(&self) -> Snapshot {
        self.published
            .lock()
            .expect("transfer progress poisoned")
            .latest
    }
}

pub(super) struct Panel {
    container: gtk::Box,
    bar: gtk::ProgressBar,
    cancel: gtk::Button,
    shown: Cell<Option<(Snapshot, bool, &'static str)>>,
}

impl Panel {
    pub(super) fn new(layout: &gtk::Box) -> Self {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        container.set_margin_start(12);
        container.set_margin_end(12);
        container.set_margin_bottom(6);
        let bar = gtk::ProgressBar::new();
        bar.set_widget_name("jwm-files-transfer-progress");
        bar.set_show_text(true);
        bar.set_hexpand(true);
        bar.set_valign(gtk::Align::Center);
        let cancel = gtk::Button::with_label("取消");
        cancel.set_widget_name("jwm-files-transfer-cancel");
        cancel.set_action_name(Some("win.cancel-file-copy"));
        container.append(&bar);
        container.append(&cancel);
        container.set_visible(false);
        layout.append(&container);
        Self {
            container,
            bar,
            cancel,
            shown: Cell::new(None),
        }
    }

    pub(super) fn connect_cancel(&self, cancel: impl Fn() + 'static) {
        self.cancel.set_action_name(None);
        self.cancel.connect_clicked(move |_| cancel());
    }

    pub(super) fn update(&self, transfer: Option<(&Transfer, &'static str)>) {
        let current = transfer.map(|(transfer, operation)| {
            (
                transfer.progress.latest(),
                transfer.cancel.check().is_err(),
                operation,
            )
        });
        let previous = self.shown.replace(current);
        if current == previous {
            return;
        }
        let Some((snapshot, cancelling, operation)) = current else {
            self.container.set_visible(false);
            self.bar.set_fraction(0.0);
            return;
        };
        self.container.set_visible(true);
        self.cancel.set_sensitive(!cancelling);
        if previous.is_none_or(|(prior, _, previous_op)| {
            prior.item != snapshot.item || previous_op != operation
        }) {
            self.bar.set_fraction(0.0);
        }
        if let CopyProgress::Staging { completed, total } = snapshot.phase {
            // Staged bytes do not mean the output has been published.
            let fraction = if total == 0 {
                0.0
            } else {
                (completed as f64 / total as f64).min(0.99)
            };
            self.bar.set_fraction(fraction);
        }
        let text = match operation {
            crate::archive_ui::EXTRACT | crate::archive_ui::COMPRESS
                if !cancelling && snapshot.phase == CopyProgress::Preparing =>
            {
                format!("正在{operation}…")
            }
            _ => status_text(snapshot, cancelling),
        };
        self.bar.set_text(Some(&text));
    }
}

fn status_text(snapshot: Snapshot, cancelling: bool) -> String {
    let prefix = snapshot
        .item
        .map_or_else(String::new, |(item, count)| format!("{item}/{count} · "));
    let phase = if cancelling {
        "正在取消…".into()
    } else {
        match snapshot.phase {
            CopyProgress::Preparing => "正在准备…".into(),
            CopyProgress::Staging { completed, total } => format!(
                "正在写入 {} / {}",
                glib::format_size_full(completed, glib::FormatSizeFlags::IEC_UNITS),
                glib::format_size_full(total, glib::FormatSizeFlags::IEC_UNITS),
            ),
            CopyProgress::Finalizing => "正在确认目标…".into(),
            CopyProgress::Verifying => "正在校验内容…".into(),
            CopyProgress::Retiring => "正在移除已校验的源…".into(),
        }
    };
    format!("{prefix}{phase}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_cancellation_origin_survives_later_window_teardown() {
        let (wake, _receive) = Wake::channel();
        let transfer = Transfer::new(wake, String::new());
        let reader = transfer.progress.clone();
        transfer.request_cancel(CancellationOrigin::User);
        transfer.request_cancel(CancellationOrigin::System);
        assert!(transfer.cancel.check().is_err());
        assert_eq!(reader.cancellation_origin(), CancellationOrigin::User);
    }

    #[test]
    fn coalesced_byte_updates_keep_the_latest_batch_item_and_phase() {
        let (wake, mut receive) = Wake::channel();
        let transfer = Transfer::new(wake, String::new());
        assert_eq!(receive.try_recv(), Ok(()));

        for completed in 0..64 {
            transfer.progress.update_item(
                0,
                2,
                CopyProgress::Staging {
                    completed,
                    total: 64,
                },
            );
        }
        assert_eq!(receive.try_recv(), Ok(()));
        let latest = transfer.progress.latest();
        assert_eq!(latest.item, Some((1, 2)));
        assert!(
            latest.phase
                == CopyProgress::Staging {
                    completed: 63,
                    total: 64
                }
        );

        transfer.progress.update_item(1, 2, CopyProgress::Verifying);
        assert_eq!(receive.try_recv(), Ok(()));
        assert_eq!(
            status_text(transfer.progress.latest(), false),
            "2/2 · 正在校验内容…"
        );
    }
}
