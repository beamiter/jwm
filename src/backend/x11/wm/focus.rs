//! ICCCM input and WM_TAKE_FOCUS decisions shared by native X11 transports.
use super::{parse_wm_hints, protocol_supported};

pub(crate) const WM_HINTS_ITEMS: u32 = 20;
pub(crate) const WM_PROTOCOL_ITEMS: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusProperties {
    pub wants_input: bool,
    pub take_focus: bool,
}

impl FocusProperties {
    /// Match the existing getters, including default input for absent hints
    /// and membership in the bounded protocol prefix when the list is longer.
    pub(crate) fn decode(hints: &[u32], protocols: &[u32], take_focus: u32) -> Self {
        Self {
            wants_input: parse_wm_hints(hints)
                .and_then(|hints| hints.input)
                .unwrap_or(true),
            take_focus: protocol_supported(protocols, take_focus),
        }
    }
}

#[cfg(test)]
pub(crate) fn compare_query_latency(
    transport: &str,
    mut sequential: impl FnMut() -> FocusProperties,
    mut pipelined: impl FnMut() -> FocusProperties,
) {
    use std::time::{Duration, Instant};
    let expected = sequential();
    assert_eq!(pipelined(), expected);
    let mut totals = [Duration::ZERO; 2];
    const ROUNDS: usize = 8;
    const PAIRS: usize = 128;
    for round in 0..ROUNDS {
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let start = Instant::now();
            for _ in 0..PAIRS {
                let properties = if mode == 0 { sequential() } else { pipelined() };
                assert_eq!(properties, expected);
            }
            totals[mode] += start.elapsed();
        }
    }
    eprintln!(
        "{transport} focus-property pair, {} samples per path, alternating order: sequential {} ns/pair, pipelined {} ns/pair",
        ROUNDS * PAIRS,
        totals[0].as_nanos() / (ROUNDS * PAIRS) as u128,
        totals[1].as_nanos() / (ROUNDS * PAIRS) as u128
    );
}
