use gtk4::{self as gtk, glib, prelude::*};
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
    confirming: AtomicBool,
}

impl Progress {
    pub(super) fn new(total: Option<u64>) -> Self {
        Self(Arc::new(Bytes {
            sent: AtomicU64::new(0),
            total: AtomicU64::new(total.unwrap_or_default()),
            known: AtomicBool::new(total.is_some()),
            confirming: AtomicBool::new(false),
        }))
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

    pub(super) fn snapshot(&self) -> (u64, Option<u64>) {
        let known = self.0.known.load(Acquire);
        (
            self.0.sent.load(Relaxed),
            known.then(|| self.0.total.load(Relaxed)),
        )
    }

    pub(super) fn monitor(&self, bar: &gtk::ProgressBar) -> Monitor {
        let mut meter = Meter::new(Instant::now(), self.snapshot().0);
        bar.set_fraction(0.0);
        meter.update(self, bar);
        bar.set_visible(true);
        let bar = bar.downgrade();
        let timer = glib::timeout_add_local(Duration::from_millis(100), {
            let (bar, progress) = (bar.clone(), self.clone());
            move || {
                if let Some(bar) = bar.upgrade() {
                    meter.update(&progress, &bar);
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
    confirming: bool,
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

    fn update(&mut self, progress: &Progress, bar: &gtk::ProgressBar) {
        let confirming = progress.0.confirming.load(Acquire);
        let (bytes, total) = progress.snapshot();
        let total = total.filter(|total| bytes <= *total);
        let rate = self.sample(Instant::now(), bytes);
        let reading = Reading {
            bytes,
            total,
            rate: if confirming { 0 } else { rate },
            confirming,
        };
        if total.is_none() && !confirming {
            bar.pulse();
        }
        if self.shown.as_ref() == Some(&reading) {
            return;
        }
        let pretty = |size| glib::format_size_full(size, glib::FormatSizeFlags::IEC_UNITS);
        let count = total.map_or_else(
            || pretty(bytes).to_string(),
            |total| format!("{} / {}", pretty(bytes), pretty(total)),
        );
        let (text, description) = if confirming {
            bar.set_fraction(1.0);
            ("正在核对写入…", format!("{count}，等待写入确认。"))
        } else {
            if let Some(total) = total {
                bar.set_fraction(if total == 0 {
                    0.0
                } else {
                    bytes as f64 / total as f64
                });
            }
            let description = if rate == 0 {
                count.clone()
            } else {
                format!("{count} · {}/s", pretty(rate))
            };
            (count.as_str(), description)
        };
        bar.set_text(Some(text));
        bar.set_tooltip_text(Some(&description));
        if self
            .shown
            .as_ref()
            .is_none_or(|shown| shown.confirming != confirming || shown.rate != reading.rate)
        {
            let accessible = if confirming {
                "等待写入确认。".to_owned()
            } else if rate == 0 {
                "正在传输文件。".to_owned()
            } else {
                format!("传输速度 {}/s", pretty(rate))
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

pub(super) struct Report {
    total: usize,
    completed: usize,
    failed: usize,
    errors: Vec<String>,
}

impl Report {
    pub(super) fn new(total: usize) -> Self {
        Self {
            total,
            completed: 0,
            failed: 0,
            errors: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, name: &OsStr, result: Result<(), String>) {
        match result {
            Ok(()) => self.completed += 1,
            Err(error) => {
                self.failed += 1;
                if self.errors.len() < 16 {
                    let name = jwm_file_core::display_native_name(name);
                    self.errors.push(format!("{name}：{error}"));
                }
            }
        }
    }

    pub(super) fn succeeded(&self) -> usize {
        self.completed
    }

    pub(super) fn summary(&self, verb: &str) -> String {
        let mut status = self.counts(verb);
        if let Some(error) = self.errors.first() {
            status.push_str(" · ");
            status.push_str(error);
        }
        status
    }

    pub(super) fn details(&self, verb: &str) -> String {
        let mut status = self.counts(verb);
        for error in &self.errors {
            status.push('\n');
            status.push_str(error);
        }
        if let Some(extra) = self
            .failed
            .checked_sub(self.errors.len())
            .filter(|extra| *extra != 0)
        {
            status.push_str(&format!("\n另有 {extra} 项失败"));
        }
        status
    }

    fn counts(&self, verb: &str) -> String {
        let skipped = self.total - self.completed - self.failed;
        let mut status = format!("{verb}成功 {} 项", self.completed);
        if self.failed != 0 {
            status.push_str(&format!(" · {} 项失败", self.failed));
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
        self.button.set_visible(report.failed != 0);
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
    fn report_distinguishes_confirmed_failures_from_unstarted_files() {
        let mut report = Report::new(4);
        report.record(OsStr::new("done"), Ok(()));
        report.record(OsStr::new("already there"), Err("同名文件".into()));
        assert_eq!(report.succeeded(), 1);
        assert_eq!(
            report.summary("下载"),
            "下载成功 1 项 · 1 项失败 · 2 项未执行 · already there：同名文件"
        );
        assert!(report.details("下载").contains("\nalready there：同名文件"));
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
