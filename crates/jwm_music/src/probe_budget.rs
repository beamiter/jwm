//! Per-scan admission for *changed* tracks. Keep OS reads off the GTK thread
//! and out of the unchanged-path loop. A narrower budget affects new work only.
use std::fs;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

const SAMPLE: Duration = Duration::from_millis(500);
const MIB: u64 = 1024 * 1024;

pub(crate) struct ProbeBudget {
    ceiling: usize,
    width: usize,
    healthy: u8,
    sampled: Option<Instant>,
}

impl ProbeBudget {
    pub(crate) fn new() -> Self {
        let ceiling = std::env::var("JWM_MUSIC_MAX_PROBES")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (1..=4).contains(n))
            .unwrap_or(2);
        Self {
            ceiling,
            width: 1,
            healthy: 0,
            sampled: None,
        }
    }

    pub(crate) fn width(&mut self, playing: bool) -> usize {
        self.admit(Instant::now(), playing, || {
            capacity(
                std::thread::available_parallelism().map_or(1, usize::from),
                available_bytes().unwrap_or(0),
                ["cpu", "io", "memory"].map(pressure),
            )
        })
    }

    fn admit(&mut self, now: Instant, playing: bool, sample: impl FnOnce() -> usize) -> usize {
        if playing || self.ceiling == 1 {
            self.width = 1;
            self.healthy = 0;
            self.sampled = Some(now);
            return 1;
        }
        let elapsed = self.sampled.map(|last| now.duration_since(last));
        if elapsed.is_some_and(|gap| gap < SAMPLE) {
            return self.width;
        }
        self.sampled = Some(now);
        let limit = self.ceiling.min(sample());
        if elapsed.is_none() {
            self.width = limit.min(2);
        } else if elapsed.is_some_and(|gap| gap > Duration::from_secs(5)) {
            // A long unchanged subtree is not evidence for extra parallelism.
            self.width = self.width.min(limit).min(2);
            self.healthy = 0;
        } else if limit <= self.width {
            self.width = limit;
            self.healthy = 0;
        } else {
            // Slow recovery, one slot per four healthy observations.
            self.healthy += 1;
            if self.healthy == 4 {
                self.width += 1;
                self.healthy = 0;
            }
        }
        self.width
    }
}

fn capacity(cpus: usize, bytes: u64, psi: [Option<f32>; 3]) -> usize {
    // Reserve 256 MiB, then budget each child at its full address-space
    // limit. This is an admission estimate, not an aggregate RSS limit.
    let slots = (bytes.saturating_sub(256 * MIB) / (512 * MIB)).min(4) as usize;
    let mut limit = slots.min(cpus / 2).max(1);
    for (value, threshold) in psi.into_iter().zip([80.0, 20.0, 2.0]) {
        match value {
            Some(percent) if percent >= threshold => return 1,
            None => limit = limit.min(2),
            _ => {}
        }
    }
    limit
}

fn pressure(resource: &str) -> Option<f32> {
    let text = fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?;
    let some = text.lines().find_map(|line| line.strip_prefix("some "))?;
    let avg = some
        .split_whitespace()
        .find_map(|s| s.strip_prefix("avg10="))?;
    avg.parse().ok().filter(|n| (0.0..=100.0).contains(n))
}

fn available_bytes() -> Option<u64> {
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    let available = info.lines().find_map(|s| s.strip_prefix("MemAvailable:"))?;
    let kib: u64 = available.split_whitespace().next()?.parse().ok()?;
    let mut bytes = kib.checked_mul(1024)?;
    // A leaf may be unlimited while a containing user slice is constrained.
    let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
    if let Some(group) = groups.lines().find_map(|s| s.strip_prefix("0::/")) {
        let path = Path::new(group);
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let root = Path::new("/sys/fs/cgroup");
        let leaf = root.join(path);
        for dir in leaf.ancestors().take_while(|p| p.starts_with(root)) {
            let max = match fs::read_to_string(dir.join("memory.max")) {
                Ok(s) if s.trim() == "max" => continue,
                Ok(s) => s.trim().parse::<u64>().ok()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            let used = fs::read_to_string(dir.join("memory.current")).ok()?;
            bytes = bytes.min(max.saturating_sub(used.trim().parse().ok()?));
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_admission_starts_bounded_and_always_yields_to_playback() {
        let mut budget = ProbeBudget::new();
        assert!((1..=budget.ceiling.min(2)).contains(&budget.width(false)));
        assert_eq!(budget.width(true), 1);
    }

    #[test]
    fn cpu_memory_and_pressure_are_independent_caps() {
        let idle = [Some(0.0); 3];
        assert_eq!(capacity(3, u64::MAX, idle), 1);
        assert_eq!(capacity(4, 1280 * MIB, idle), 2);
        assert_eq!(capacity(8, 1280 * MIB - 1, idle), 1);
        assert_eq!(capacity(8, 2304 * MIB, idle), 4);
        assert_eq!(capacity(16, 0, idle), 1);
        for (i, value) in [80.0, 20.0, 2.0].into_iter().enumerate() {
            let mut busy = idle;
            busy[i] = Some(value);
            assert_eq!(capacity(16, u64::MAX, busy), 1);
            busy[i] = None;
            assert_eq!(capacity(16, u64::MAX, busy), 2);
        }
    }

    #[test]
    fn playback_preempts_cached_width_and_recovery_requires_fresh_samples() {
        let mut budget = ProbeBudget::new();
        budget.ceiling = 4;
        let t = Instant::now();
        for i in 0..=8 {
            assert_eq!(
                budget.admit(t + SAMPLE * i, false, || 4),
                2 + i as usize / 4
            );
        }
        let now = t + SAMPLE * 8;
        assert_eq!(budget.admit(now, false, || panic!("resampled")), 4);
        let now = now + Duration::from_secs(6);
        assert_eq!(budget.admit(now, false, || 4), 2);
        assert_eq!(budget.admit(now, true, || panic!("polled")), 1);
        assert_eq!(budget.admit(now, false, || panic!("resampled")), 1);
        for i in 1..=3 {
            assert_eq!(budget.admit(now + SAMPLE * i, false, || 4), 1);
        }
        assert_eq!(budget.admit(now + SAMPLE * 4, false, || 1), 1);
        assert_eq!(budget.admit(now + SAMPLE * 5, false, || 4), 1);
        budget.ceiling = 2;
        for i in 6..=20 {
            assert_eq!(
                budget.admit(now + SAMPLE * i, false, || 4),
                if i < 8 { 1 } else { 2 }
            );
        }
        assert_eq!(budget.admit(now + SAMPLE * 21, false, || 1), 1);
    }
}
