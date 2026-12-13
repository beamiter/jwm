//! Shared target for a desktop-wide render pass. Build it from the active
//! mode list at startup and on topology changes, never by polling per frame.
//! KMS still schedules each head using its exact mode interval and events.
use std::time::Duration;

/// Convert the backend-facing millihertz representation to the nearest whole Hz.
///
/// Output enumeration preserves fractional rates such as 120.081 Hz as
/// 120_081 mHz. Compositor policy (blur tiers, frame pacing) intentionally uses
/// whole Hz and must never consume the raw millihertz value directly.
pub fn refresh_millihz_to_hz(refresh_millihz: u32) -> u32 {
    if refresh_millihz == 0 {
        return 0;
    }
    ((refresh_millihz as u64 + 500) / 1000).clamp(1, u32::MAX as u64) as u32
}

/// Ignore corrupt timings that could turn a timer into a busy loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameClock {
    pub(crate) hz: u32,
    pub(crate) period: Duration,
}

impl FrameClock {
    pub(crate) fn from_rates(rates: impl IntoIterator<Item = u32>) -> Self {
        let hz = rates
            .into_iter()
            .filter(|hz| (24..=1000).contains(hz))
            .max()
            .unwrap_or(60);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(hz));
        Self { hz, period }
    }
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::from_rates([])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nominal_rates_round_once_and_ignore_unknown_outputs() {
        for (mhz, hz) in [
            (0, 0),
            (59_940, 60),
            (119_880, 120),
            (143_998, 144),
            (240_000, 240),
        ] {
            assert_eq!(refresh_millihz_to_hz(mhz), hz);
        }
        let mixed =
            FrameClock::from_rates([0, 59_940, 239_998, u32::MAX].map(refresh_millihz_to_hz));
        assert_eq!(mixed.hz, 240);
        assert_eq!(FrameClock::from_rates([0, 0]), FrameClock::default());
        assert_eq!(FrameClock::from_rates([0, 30]).hz, 30);
    }
}
