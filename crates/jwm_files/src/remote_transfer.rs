use crate::transfer_progress::{Phase, byte_count, format_bytes, pending_fraction};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
    time::{Duration, Instant},
};

const RATE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(super) struct Progress(Arc<Bytes>);

struct Bytes {
    sent: AtomicU64,
    total: AtomicU64,
    known: AtomicBool,
    transferring: AtomicBool,
    confirming: AtomicBool,
    publication_possible: AtomicBool,
}

impl Progress {
    pub(super) fn new(total: Option<u64>) -> Self {
        Self(Arc::new(Bytes {
            sent: AtomicU64::new(0),
            total: AtomicU64::new(total.unwrap_or_default()),
            known: AtomicBool::new(total.is_some()),
            transferring: AtomicBool::new(false),
            confirming: AtomicBool::new(false),
            publication_possible: AtomicBool::new(false),
        }))
    }

    pub(super) fn transferring(&self) {
        self.0.transferring.store(true, Release);
    }

    pub(super) fn set_total(&self, total: u64) {
        self.0.total.store(total, Relaxed);
        self.0.known.store(true, Release);
    }

    pub(super) fn advance(&self, bytes: u64) {
        self.0.sent.fetch_add(bytes, Relaxed);
    }

    pub(super) fn confirming(&self) {
        self.0.confirming.store(true, Release);
    }

    /// Set before sending a commit, and clear only on definite refusal.
    pub(super) fn publication_possible(&self, possible: bool) {
        self.0.publication_possible.store(possible, Release);
    }

    pub(super) fn rejected_during_preparation(&self) {
        self.publication_possible(false);
        self.0.confirming.store(false, Release);
        self.0.transferring.store(false, Release);
    }

    fn phase(&self) -> Phase {
        if self.0.confirming.load(Acquire) {
            Phase::Confirming
        } else if self.0.transferring.load(Acquire) {
            Phase::Transferring
        } else {
            Phase::Preparing
        }
    }

    pub(super) fn finish(&self, result: Result<(), String>, cancel: &gio::Cancellable) -> Outcome {
        match result {
            Ok(()) => Outcome::Succeeded,
            Err(error) if self.0.publication_possible.load(Acquire) => Outcome::Uncertain(error),
            Err(error) if cancel.is_cancelled() => Outcome::Stopped(error),
            Err(error) => Outcome::Failed(self.phase(), error),
        }
    }

    pub(super) fn snapshot(&self) -> (u64, Option<u64>) {
        let known = self.0.known.load(Acquire);
        (
            self.0.sent.load(Relaxed),
            known.then(|| self.0.total.load(Relaxed)),
        )
    }

    pub(super) fn monitor(&self, bar: &gtk::ProgressBar, cancel: &gio::Cancellable) -> Monitor {
        let mut meter = Meter::new(Instant::now(), self.snapshot().0);
        bar.set_fraction(0.0);
        meter.update(self, bar, cancel);
        bar.set_visible(true);
        let bar = bar.downgrade();
        let timer = glib::timeout_add_local(Duration::from_millis(100), {
            let (bar, progress, cancel) = (bar.clone(), self.clone(), cancel.clone());
            move || {
                if let Some(bar) = bar.upgrade() {
                    meter.update(&progress, &bar, &cancel);
                }
                glib::ControlFlow::Continue
            }
        });
        Monitor {
            timer: Some(timer),
            bar,
        }
    }
}

#[derive(PartialEq, Eq)]
struct Reading {
    bytes: u64,
    total: Option<u64>,
    rate: u64,
    phase: Phase,
}

struct Meter {
    since: Instant,
    sampled: u64,
    rate: u64,
    shown: Option<Reading>,
}

impl Meter {
    fn new(now: Instant, bytes: u64) -> Self {
        Self {
            since: now,
            sampled: bytes,
            rate: 0,
            shown: None,
        }
    }

    fn sample(&mut self, now: Instant, bytes: u64) -> u64 {
        let elapsed = now.duration_since(self.since);
        if elapsed >= RATE_INTERVAL {
            self.rate = (bytes.saturating_sub(self.sampled) as f64 / elapsed.as_secs_f64()) as u64;
            self.since = now;
            self.sampled = bytes;
        }
        self.rate
    }

    fn update(&mut self, progress: &Progress, bar: &gtk::ProgressBar, cancel: &gio::Cancellable) {
        let mut phase = progress.phase();
        if phase != Phase::Confirming && cancel.is_cancelled() {
            phase = Phase::Cancelling;
        }
        let (bytes, total) = progress.snapshot();
        let total = total.filter(|total| bytes <= *total);
        let rate = self.sample(Instant::now(), bytes);
        let reading = Reading {
            bytes,
            total,
            rate: if phase == Phase::Transferring {
                rate
            } else {
                0
            },
            phase,
        };
        if total.is_none() && phase == Phase::Transferring {
            bar.pulse();
        }
        if self.shown.as_ref() == Some(&reading) {
            return;
        }
        if let Some(total) = total {
            bar.set_fraction(pending_fraction(bytes, total));
        }
        let count = byte_count(bytes, total);
        let text = match phase {
            Phase::Transferring => format!("{} {count}", phase.label()),
            _ => phase.label().to_owned(),
        };
        let description = if reading.rate == 0 {
            format!("{} {count}", phase.label())
        } else {
            format!("{text} · {}/s", format_bytes(reading.rate))
        };
        bar.set_text(Some(&text));
        bar.set_tooltip_text(Some(&description));
        if self
            .shown
            .as_ref()
            .is_none_or(|shown| shown.phase != phase || shown.rate != reading.rate)
        {
            let accessible = if reading.rate == 0 {
                phase.label().to_owned()
            } else {
                format!("传输速度 {}/s", format_bytes(reading.rate))
            };
            crate::browser_chrome::accessible_text(bar, "传输进度", Some(&accessible));
        }
        self.shown = Some(reading);
    }
}

pub(super) struct Monitor {
    timer: Option<glib::SourceId>,
    bar: glib::WeakRef<gtk::ProgressBar>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        if let Some(bar) = self.bar.upgrade() {
            bar.set_visible(false);
        }
    }
}

pub(super) enum Outcome {
    Succeeded,
    Failed(Phase, String),
    Stopped(String),
    Uncertain(String),
}

pub(super) struct Report {
    total: usize,
    completed: usize,
    failed: usize,
    stopped: usize,
    uncertain: usize,
    errors: Vec<(String, String)>,
}

impl Report {
    pub(super) fn new(total: usize) -> Self {
        Self {
            total,
            completed: 0,
            failed: 0,
            stopped: 0,
            uncertain: 0,
            errors: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, name: &OsStr, route: String, outcome: Outcome) {
        let (error, status) = match outcome {
            Outcome::Succeeded => {
                self.completed += 1;
                return;
            }
            Outcome::Failed(phase, error) => {
                self.failed += 1;
                (error, format!("{}阶段，目标未发布", phase.failure_stage()))
            }
            Outcome::Stopped(error) => {
                self.stopped += 1;
                (error, "已请求取消，目标未发布".to_owned())
            }
            Outcome::Uncertain(error) => {
                self.uncertain += 1;
                (error, "请先核对目标再决定是否重试".to_owned())
            }
        };
        if self.errors.len() < 16 {
            let name = jwm_file_core::display_native_name(name);
            self.errors
                .push((format!("{name}：{error}"), format!("{status} · {route}")));
        }
    }

    pub(super) fn destination_may_have_changed(&self) -> bool {
        self.completed != 0 || self.uncertain != 0
    }

    pub(super) fn summary(&self, verb: &str, destination: &str) -> String {
        let mut status = self.counts(verb);
        status.push_str(" · ");
        if let Some((error, context)) = self.errors.first() {
            status.push_str(error);
            status.push_str(" · ");
            status.push_str(context);
        } else {
            status.push_str(destination);
        }
        status
    }

    pub(super) fn details(&self, verb: &str) -> String {
        let mut status = self.counts(verb);
        for (error, context) in &self.errors {
            status.push('\n');
            status.push_str(error);
            status.push('\n');
            status.push_str(context);
        }
        if let Some(extra) = (self.failed + self.stopped + self.uncertain)
            .checked_sub(self.errors.len())
            .filter(|extra| *extra != 0)
        {
            status.push_str(&format!("\n另有 {extra} 项需要查看"));
        }
        status
    }

    fn counts(&self, verb: &str) -> String {
        let skipped = self.total - self.completed - self.failed - self.stopped - self.uncertain;
        let mut status = format!("{verb}成功 {} 项", self.completed);
        if self.failed != 0 {
            status.push_str(&format!(" · {} 项失败", self.failed));
        }
        if self.stopped != 0 {
            status.push_str(&format!(" · {} 项取消期间停止", self.stopped));
        }
        if self.uncertain != 0 {
            status.push_str(&format!(" · {} 项需核对", self.uncertain));
        }
        if skipped != 0 {
            status.push_str(&format!(" · {skipped} 项未执行"));
        }
        status
    }
}

pub(super) struct Details {
    pub(super) button: gtk::MenuButton,
    content: gtk::Label,
}

impl Details {
    pub(super) fn new() -> Self {
        let content = gtk::Label::builder()
            .wrap(true)
            .selectable(true)
            .xalign(0.0)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .min_content_width(320)
            .max_content_width(540)
            .max_content_height(320)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .child(&content)
            .build();
        let popover = gtk::Popover::builder().child(&scroller).build();
        let button = gtk::MenuButton::builder()
            .label("详情")
            .popover(&popover)
            .visible(false)
            .build();
        button.set_widget_name("jwm-files-remote-transfer-details");
        Self { button, content }
    }

    pub(super) fn set_report(&self, report: &Report, verb: &str) {
        self.content.set_text(&report.details(verb));
        self.button.set_visible(report.completed != report.total);
    }

    pub(super) fn clear(&self) {
        self.button.popdown();
        self.button.set_visible(false);
        self.content.set_text("");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_distinguishes_failures_cancellation_and_unconfirmed_publication() {
        let route = "sftp://test/dir → /tmp/destination";
        let mut report = Report::new(6);
        report.record(OsStr::new("done"), route.into(), Outcome::Succeeded);
        report.record(
            OsStr::new("existing"),
            route.into(),
            Outcome::Failed(Phase::Preparing, "同名文件".into()),
        );
        report.record(
            OsStr::new("stopped"),
            route.into(),
            Outcome::Stopped("已取消".into()),
        );
        report.record(
            OsStr::new("unconfirmed"),
            route.into(),
            Outcome::Uncertain("连接已断开".into()),
        );
        assert!(report.destination_may_have_changed());
        assert_eq!(
            report.summary("下载", "/tmp"),
            format!(
                "下载成功 1 项 · 1 项失败 · 1 项取消期间停止 · 1 项需核对 · 2 项未执行 · existing：同名文件 · 准备阶段，目标未发布 · {route}"
            )
        );
        assert!(report.details("下载").contains(&format!(
            "\nunconfirmed：连接已断开\n请先核对目标再决定是否重试 · {route}"
        )));
    }

    #[test]
    fn possible_publication_takes_priority_over_cancellation() {
        let progress = Progress::new(None);
        let cancel = gio::Cancellable::new();
        let failed = || Err("test error".into());
        assert!(matches!(
            progress.finish(failed(), &cancel),
            Outcome::Failed(Phase::Preparing, _)
        ));
        progress.transferring();
        assert!(matches!(
            progress.finish(failed(), &cancel),
            Outcome::Failed(Phase::Transferring, _)
        ));
        progress.confirming();
        progress.publication_possible(true);
        cancel.cancel();
        assert!(matches!(
            progress.finish(Ok(()), &cancel),
            Outcome::Succeeded
        ));
        assert!(matches!(
            progress.finish(failed(), &cancel),
            Outcome::Uncertain(_)
        ));
        progress.publication_possible(false);
        assert!(matches!(
            progress.finish(failed(), &cancel),
            Outcome::Stopped(_)
        ));
    }

    #[test]
    fn progress_shares_payload_counts_and_resolves_a_previously_unknown_total() {
        let progress = Progress::new(None);
        let producer = progress.clone();
        let bytes = std::thread::spawn(move || {
            producer.advance(5);
            producer.set_total(8);
            producer.advance(3);
        });
        bytes.join().unwrap();
        assert_eq!(progress.snapshot(), (8, Some(8)));
    }

    #[test]
    fn meter_samples_active_rate_and_clears_it_during_a_stall() {
        let start = Instant::now();
        let mut meter = Meter::new(start, 10);
        assert_eq!(meter.sample(start + Duration::from_millis(400), 80), 0);
        assert_eq!(meter.sample(start + Duration::from_secs(1), 110), 100);
        assert_eq!(meter.sample(start + Duration::from_millis(1_500), 200), 100);
        assert_eq!(meter.sample(start + Duration::from_secs(2), 310), 200);
        assert_eq!(meter.sample(start + Duration::from_secs(3), 310), 0);
    }
}
