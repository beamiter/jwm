//! X11 compositor timing at the successful platform-swap boundary.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const FRAME_SAMPLES: usize = 120;
const INPUT_SAMPLES: usize = 300;

/// Keep the allocation bounded even on the first wrap.
fn append(samples: &mut VecDeque<f32>, limit: usize, value: f32) {
    if samples.len() == limit {
        samples.pop_front();
    }
    samples.push_back(value);
}

/// Frame timing statistics for debug HUDs and lightweight telemetry.
#[derive(Default)]
pub(crate) struct FrameStats {
    pub(crate) frame_count: u64,
    fps_epoch: Option<(Instant, u64)>,
    fps: f32,
    /// Successful swap-to-swap intervals, in milliseconds. Damage-driven
    /// idle gaps belong here, but must never lower adaptive blur quality.
    pub(crate) frame_times_ms: VecDeque<f32>,
    last_swap: Option<Instant>,
    /// Smoothed pre-swap work divided by the current refresh budget.
    work_fraction: f32,
    pub(crate) draw_calls: u32,
    pub(crate) blur_cache_hits: u64,
    pub(crate) blur_cache_misses: u64,
    pub(crate) last_input_time: Option<Instant>,
    pub(crate) latency_samples: VecDeque<f32>,
}

impl FrameStats {
    pub(crate) fn new() -> Self {
        Self {
            frame_times_ms: VecDeque::with_capacity(FRAME_SAMPLES),
            latency_samples: VecDeque::with_capacity(INPUT_SAMPLES),
            ..Self::default()
        }
    }

    /// Count a frame only after GLX/EGL reports a successful swap. The
    /// latest pointer event is consumed at most once, even during a benchmark.
    /// This measures the CPU boundary, with no assumed scanout/display delay.
    pub(crate) fn swapped(
        &mut self,
        now: Instant,
        render_work: Duration,
        period: Duration,
    ) -> Option<f32> {
        self.frame_count = self.frame_count.saturating_add(1);
        let work = (render_work.as_secs_f32() / period.as_secs_f32()).min(1.0);
        if let Some(last) = self.last_swap.replace(now) {
            let interval = now.saturating_duration_since(last);
            append(
                &mut self.frame_times_ms,
                FRAME_SAMPLES,
                interval.as_secs_f32() * 1000.0,
            );
            self.work_fraction = if interval >= Duration::from_secs(1) {
                work
            } else {
                self.work_fraction + (work - self.work_fraction) / 8.0
            };
        } else {
            self.work_fraction = work;
        }
        let (start, count) = *self.fps_epoch.get_or_insert((now, self.frame_count));
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_secs(1) {
            // The ring is smaller than one second at high refresh rates.
            self.fps = (self.frame_count - count) as f32 / elapsed.as_secs_f32();
            self.fps_epoch = Some((now, self.frame_count));
        }
        let elapsed = now.checked_duration_since(self.last_input_time.take()?)?;
        let latency = elapsed.as_secs_f32() * 1000.0;
        append(&mut self.latency_samples, INPUT_SAMPLES, latency);
        Some(latency)
    }

    pub(crate) fn fps(&self, now: Instant) -> f32 {
        if self
            .last_swap
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(1))
        {
            self.fps
        } else {
            0.0
        }
    }

    pub(crate) fn work_percent(&self) -> u32 {
        (self.work_fraction * 100.0).round() as u32
    }

    pub(crate) fn interval_summary_ms(&self) -> (f32, f32, f32) {
        if self.frame_times_ms.is_empty() {
            return (0.0, 0.0, 0.0);
        }
        let (mut sum, mut min, mut max) = (0.0, f32::MAX, 0f32);
        for &dt in &self.frame_times_ms {
            sum += dt;
            min = min.min(dt);
            max = max.max(dt);
        }
        (sum / self.frame_times_ms.len() as f32, min, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_stats_start_empty_with_expected_capacities() {
        let stats = FrameStats::new();
        assert_eq!(stats.frame_count, 0);
        assert_eq!(stats.fps(Instant::now()), 0.0);
        assert_eq!(stats.frame_times_ms.capacity(), 120);
        assert_eq!(stats.latency_samples.capacity(), 300);
        assert!(stats.last_input_time.is_none());
        assert_eq!(stats.interval_summary_ms(), (0.0, 0.0, 0.0));
    }

    #[test]
    fn high_refresh_fps_is_independent_of_the_history_capacity() {
        let start = Instant::now();
        for hz in [60_u64, 144, 240, 360] {
            let mut stats = FrameStats::new();
            for frame in 0..=2 * hz {
                let at = start + Duration::from_nanos(frame * 1_000_000_000 / hz);
                stats.last_input_time = Some(at - Duration::from_millis(1));
                stats.swapped(at, Duration::ZERO, Duration::from_nanos(1_000_000_000 / hz));
            }
            assert_eq!(stats.frame_count, 2 * hz + 1);
            assert_eq!(stats.fps(start + Duration::from_secs(2)), hz as f32);
            assert_eq!(stats.fps(start + Duration::from_secs(3)), 0.0);
            let (avg, min, max) = stats.interval_summary_ms();
            assert!((avg - 1000.0 / hz as f32).abs() < 0.001);
            assert!((max - min).abs() < 0.001);
            assert_eq!(stats.frame_times_ms.len(), FRAME_SAMPLES);
            assert_eq!(stats.frame_times_ms.capacity(), FRAME_SAMPLES);
            assert_eq!(stats.latency_samples.len(), (2 * hz + 1).min(300) as usize);
            assert_eq!(stats.latency_samples.capacity(), INPUT_SAMPLES);
        }
    }

    #[test]
    fn input_ends_at_first_successful_swap_without_a_display_estimate() {
        let mut stats = FrameStats::new();
        let now = Instant::now();
        let period = Duration::from_millis(10);
        stats.last_input_time = Some(now);
        let end = now + Duration::from_micros(2500);
        assert_eq!(stats.swapped(end, Duration::ZERO, period), Some(2.5));
        assert!(stats.frame_times_ms.is_empty());
        assert_eq!(stats.swapped(end + period, Duration::ZERO, period), None);
        assert_eq!(stats.latency_samples, [2.5]);
        assert_eq!(stats.interval_summary_ms(), (10.0, 10.0, 10.0));
    }

    #[test]
    fn long_idle_and_blocking_swap_do_not_look_like_render_pressure() {
        let mut stats = FrameStats::new();
        let now = Instant::now();
        let period = Duration::from_millis(10);
        stats.swapped(now, period * 2, period);
        assert_eq!(stats.work_percent(), 100);
        for delay in [2000, 2010, 2040] {
            stats.swapped(now + Duration::from_millis(delay), period / 5, period);
            assert_eq!(stats.work_percent(), 20);
        }
        assert_eq!(stats.interval_summary_ms().2, 2000.0);
    }
}
