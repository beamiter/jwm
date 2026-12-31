//! Latest-only admission for the GTK timeline. An idle gap need not wait for
//! the unrelated UI refresh timer, but a drag must not flood flushing seeks.
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

type Target = (u64, f64);
const MIN_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Default)]
struct Mailbox {
    pending: Cell<Option<Target>>,
    armed: Cell<bool>,
    closed: Cell<bool>,
    last_finished: Cell<Option<Instant>>,
}

impl Mailbox {
    fn replace(&self, target: Option<Target>) {
        if !self.closed.get() {
            self.pending.set(target);
        }
    }

    fn arm(&self, now: Instant) -> Option<Duration> {
        if self.closed.get() || self.armed.get() || self.pending.get().is_none() {
            return None;
        }
        self.armed.set(true);
        Some(self.last_finished.get().map_or(Duration::ZERO, |last| {
            MIN_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        }))
    }

    fn begin(&self) -> Option<Target> {
        // Keep armed while the dispatch callback runs: even a nested input
        // callback can only replace the single pending target.
        self.pending.take()
    }

    fn finish(&self, now: Instant, dispatched: bool) {
        if dispatched {
            self.last_finished.set(Some(now));
        }
        self.armed.set(false);
    }

    fn close(&self) {
        self.closed.set(true);
        self.pending.set(None);
    }
}

#[derive(Default)]
pub(crate) struct SeekDispatch {
    mailbox: Mailbox,
}

impl SeekDispatch {
    pub(crate) fn request(self: &Rc<Self>, target: Option<Target>, dispatch: Rc<dyn Fn(Target)>) {
        self.mailbox.replace(target);
        self.schedule(dispatch);
    }

    fn schedule(self: &Rc<Self>, dispatch: Rc<dyn Fn(Target)>) {
        let Some(delay) = self.mailbox.arm(Instant::now()) else {
            return;
        };
        let state = Rc::clone(self);
        // GLib's millisecond timer truncates sub-ms durations. Round up so
        // the next seek cannot be admitted before the 33-ms throttle.
        let delay = Duration::from_millis(delay.as_nanos().div_ceil(1_000_000) as u64);
        // No seek is performed synchronously inside value-changed. A
        // single default-priority source coalesces queued input and keeps
        // the old lower bound between completed flushing seeks.
        gtk::glib::timeout_add_local_once(delay, move || {
            let target = state.mailbox.begin();
            if let Some(target) = target {
                dispatch(target);
            }
            state.mailbox.finish(Instant::now(), target.is_some());
            state.schedule(dispatch);
        });
    }

    pub(crate) fn pending_for(&self, source: Option<u64>) -> bool {
        self.mailbox
            .pending
            .get()
            .is_some_and(|(id, _)| source == Some(id))
    }

    pub(crate) fn cancel(&self) {
        self.mailbox.replace(None);
    }

    pub(crate) fn close(&self) {
        self.mailbox.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_dispatch_is_immediate_and_burst_keeps_latest() {
        let m = Mailbox::default();
        let t = Instant::now();
        m.replace(Some((1, 1.)));
        assert_eq!(m.arm(t), Some(Duration::ZERO));
        for i in 2..=100 {
            m.replace(Some((1, f64::from(i))));
            assert_eq!(m.arm(t), None);
        }
        assert_eq!(m.begin(), Some((1, 100.)));
        m.finish(t, true);
        assert_eq!(m.arm(t), None);
        m.replace(Some((1, 101.)));
        assert_eq!(
            m.arm(t + Duration::from_millis(3)),
            Some(Duration::from_millis(30))
        );
        assert_eq!(m.begin(), Some((1, 101.)));
        m.finish(t + MIN_INTERVAL, true);
        m.replace(Some((1, 102.)));
        assert_eq!(m.arm(t + MIN_INTERVAL * 2), Some(Duration::ZERO));
    }

    #[test]
    fn nested_request_is_not_dispatched_reentrantly() {
        let m = Mailbox::default();
        let t = Instant::now();
        m.replace(Some((1, 1.)));
        assert_eq!(m.arm(t), Some(Duration::ZERO));
        assert_eq!(m.begin(), Some((1, 1.)));
        m.replace(Some((1, 2.)));
        m.replace(Some((2, 3.)));
        assert_eq!(m.arm(t), None);
        m.finish(t, true);
        assert_eq!(m.arm(t), Some(MIN_INTERVAL));
        assert_eq!(m.begin(), Some((2, 3.)));
    }

    #[test]
    fn cleared_and_closed_requests_cannot_reach_dispatch() {
        let m = Mailbox::default();
        let t = Instant::now();
        m.replace(Some((1, 1.)));
        assert_eq!(m.arm(t), Some(Duration::ZERO));
        m.replace(None);
        assert_eq!(m.begin(), None);
        m.finish(t, false);
        m.replace(Some((2, 1.)));
        assert_eq!(m.arm(t), Some(Duration::ZERO));
        m.close();
        m.replace(Some((2, 2.)));
        assert_eq!(m.begin(), None);
        m.finish(t, false);
        assert_eq!(m.arm(t), None);
    }

    #[test]
    fn glib_source_coalesces_actual_main_context_callbacks() {
        let _serial = crate::DEFAULT_CONTEXT_TEST_LOCK.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _guard = context.acquire().expect("own test GLib context");
        let state = Rc::new(SeekDispatch::default());
        let calls = Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = calls.clone();
        let dispatch: Rc<dyn Fn(Target)> =
            Rc::new(move |target| sink.borrow_mut().push((Instant::now(), target)));
        state.request(Some((1, 1.)), dispatch.clone());
        state.request(Some((1, 2.)), dispatch.clone());
        assert!(calls.borrow().is_empty());
        while calls.borrow().is_empty() {
            context.iteration(true);
        }
        assert_eq!(calls.borrow()[0].1, (1, 2.));
        state.request(Some((2, 3.)), dispatch.clone());
        state.request(Some((2, 4.)), dispatch.clone());
        assert!(state.pending_for(Some(2)));
        assert!(!state.pending_for(Some(1)));
        while calls.borrow().len() < 2 {
            context.iteration(true);
        }
        assert_eq!(calls.borrow()[1].1, (2, 4.));
        assert!(calls.borrow()[1].0.duration_since(calls.borrow()[0].0) >= MIN_INTERVAL);
        assert!(!state.pending_for(Some(2)));
        state.request(Some((2, 5.)), dispatch.clone());
        state.cancel();
        assert!(!state.pending_for(Some(2)));
        while state.mailbox.armed.get() {
            context.iteration(true);
        }
        assert_eq!(calls.borrow().len(), 2);
        state.request(Some((2, 6.)), dispatch.clone());
        while calls.borrow().len() < 3 {
            context.iteration(true);
        }
        assert_eq!(calls.borrow()[2].1, (2, 6.));
        state.request(Some((2, 7.)), dispatch);
        state.close();
        // Drain the one outstanding timer, without permitting a seek.
        while state.mailbox.armed.get() {
            context.iteration(true);
        }
        assert_eq!(calls.borrow().len(), 3);
    }

    #[test]
    #[ignore = "paired wall-clock GLib admission diagnostic, not end-to-end playback"]
    fn compare_idle_admission_latency() {
        let _serial = crate::DEFAULT_CONTEXT_TEST_LOCK.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _guard = context.acquire().expect("own benchmark GLib context");

        let measure = |phase: u64, candidate: bool| {
            let input = Rc::new(Cell::new(None::<Instant>));
            let observed = Rc::new(Cell::new(None::<Duration>));
            let state = Rc::new(SeekDispatch::default());
            let record: Rc<dyn Fn(Target)> = {
                let input = input.clone();
                let observed = observed.clone();
                Rc::new(move |target| {
                    assert_eq!(target, (1, 2.));
                    assert!(observed.get().is_none());
                    observed.set(Some(input.get().unwrap().elapsed()));
                })
            };
            let tick = {
                let input = input.clone();
                let observed = observed.clone();
                let record = record.clone();
                gtk::glib::timeout_add_local(MIN_INTERVAL, move || {
                    if !candidate && input.get().is_some() && observed.get().is_none() {
                        record((1, 2.));
                    }
                    gtk::glib::ControlFlow::Continue
                })
            };
            let emit = {
                let input = input.clone();
                let state = state.clone();
                let record = record.clone();
                move || {
                    input.set(Some(Instant::now()));
                    if candidate {
                        state.request(Some((1, 2.)), record);
                    }
                }
            };
            gtk::glib::timeout_add_local_once(Duration::from_millis(phase), emit);
            let deadline = Instant::now() + Duration::from_secs(2);
            while observed.get().is_none() && Instant::now() < deadline {
                context.iteration(true);
            }
            tick.remove();
            state.close();
            observed
                .get()
                .expect("timer admitted exact target")
                .as_secs_f64()
                * 1000.
        };

        let mut baseline = Vec::new();
        let mut candidate = Vec::new();
        for repeat in 0..8 {
            for phase in [1, 6, 11, 16, 21, 26, 31] {
                let (old, new) = if repeat % 2 == 0 {
                    (measure(phase, false), measure(phase, true))
                } else {
                    let new = measure(phase, true);
                    (measure(phase, false), new)
                };
                baseline.push(old);
                candidate.push(new);
                println!("SEEK_ADMISSION phase_ms={phase} old_ms={old:.6} new_ms={new:.6}");
            }
        }
        for (name, mut values) in [("refresh", baseline), ("event", candidate)] {
            values.sort_by(f64::total_cmp);
            println!(
                "SEEK_ADMISSION {name} n={} p50_ms={:.6} p95_ms={:.6}",
                values.len(),
                (values[27] + values[28]) / 2.,
                values[53]
            );
        }
    }
}
