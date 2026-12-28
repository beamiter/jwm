//! Constant-rate calculations for distances and data transfers.
//! Both quantities and the output unit must be explicit.

use super::super::{format_conversion, tokenize};
use super::{CalculationDetails, Dimension, QueryMode, Token, UNITS, Unit, quantity};

// Share a single scale between a size and its rate. Bare "Mb" and "Gb"
// remain invalid storage units. For a rate, Mbps and MBps differ by eight.
pub(super) fn data_unit(name: &str) -> Option<Unit> {
    let per_second = name
        .strip_suffix("/s")
        .or_else(|| name.strip_suffix("/秒"))
        .or_else(|| name.strip_suffix("每秒"))
        .or_else(|| name.strip_suffix(" per second"))
        .or_else(|| {
            let short = name.strip_suffix("ps")?;
            short.ends_with(['b', 'B']).then_some(short)
        });
    let base = match per_second {
        Some("b") => "bit",
        Some("kb" | "Kb") => "kbit",
        Some("Mb") => "Mbit",
        Some("Gb") => "Gbit",
        Some("Tb") => "Tbit",
        _ => per_second.unwrap_or(name),
    };
    let (size, rate, scale) = match base {
        "B" | "byte" | "bytes" | "字节" => ("B", "B/s", 1.0),
        "kB" | "KB" | "千字节" => ("kB", "kB/s", 1e3),
        "MB" | "兆字节" => ("MB", "MB/s", 1e6),
        "GB" | "吉字节" => ("GB", "GB/s", 1e9),
        "TB" | "太字节" => ("TB", "TB/s", 1e12),
        "KiB" => ("KiB", "KiB/s", 1024.0),
        "MiB" => ("MiB", "MiB/s", 1_048_576.0),
        "GiB" => ("GiB", "GiB/s", 1_073_741_824.0),
        "TiB" => ("TiB", "TiB/s", 1_099_511_627_776.0),
        "bit" | "bits" | "比特" => ("bit", "bps", 1.0 / 8.0),
        "kbit" | "Kbit" | "千比特" => ("kbit", "kbps", 1e3 / 8.0),
        "Mbit" | "兆比特" => ("Mbit", "Mbps", 1e6 / 8.0),
        "Gbit" | "吉比特" => ("Gbit", "Gbps", 1e9 / 8.0),
        "Tbit" | "太比特" => ("Tbit", "Tbps", 1e12 / 8.0),
        _ => return None,
    };
    Some(if per_second.is_some() {
        Unit {
            dimension: Dimension::DataRate,
            symbol: rate,
            scale,
        }
    } else {
        Unit {
            dimension: Dimension::Storage,
            symbol: size,
            scale,
        }
    })
}

pub(super) struct RateQuery<'a> {
    first: &'a str,
    second: &'a str,
}

impl<'a> RateQuery<'a> {
    pub(super) fn parse(text: &'a str, target: Dimension) -> Option<Self> {
        use Dimension::*;
        let (separator, chinese) = match target {
            Time => (" at ", "按"),
            Storage | Length => (" for ", "持续"),
            DataRate | Speed => (" over ", "用时"),
            _ => return None,
        };
        let (first, second) = text
            .split_once(separator)
            .or_else(|| text.split_once(chinese))?;
        Some(Self {
            first,
            second: second.trim(),
        })
    }

    pub(super) fn solve(
        self,
        start: usize,
        tokens: &[Token],
        target: Unit,
        explain: bool,
    ) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
        use Dimension::*;
        let (second_tokens, second_start) = tokenize(self.second).ok_or(UNITS)?;
        // Only a time target is shared. The rate must be a single unit,
        // whereas the first operand may contain mixed lengths or sizes.
        let (first_dim, second_dim, heading) = match target.dimension {
            Time if super::unit(self.second[second_start..].trim())
                .is_some_and(|u| u.dimension == Speed) =>
            {
                (Length, Speed, "Travel time")
            }
            Time => (Storage, DataRate, "Transfer time"),
            Length => (Speed, Time, "Distance"),
            Speed => (Length, Time, "Average speed"),
            Storage => (DataRate, Time, "Transferred data"),
            DataRate => (Storage, Time, "Average data rate"),
            _ => return Err(UNITS),
        };
        let (a, left) = quantity(self.first, start, tokens, first_dim)?;
        let (b, right) = quantity(self.second, second_start, &second_tokens, second_dim)?;
        let multiply = matches!(target.dimension, Storage | Length);
        let travel = matches!(first_dim, Length | Speed);
        if a < 0.0 || b < 0.0 || (!multiply && b == 0.0) {
            return Err(if travel {
                "Check distance, speed and duration"
            } else {
                "Check transfer size, rate and duration"
            });
        }
        let combine = |x: f64| if multiply { x * b } else { x / b };
        let raw = combine(a);
        // A product or quotient can overflow or lose significant bits
        // before the unit scale brings it back into range. Move 128
        // binary places between the operands and the scale in that case.
        // This covers the unit ratios (under 2^64) plus the 52 bits
        // needed to normalize even the smallest subnormal result.
        let (amount, shift) = if raw.is_normal() || a == 0.0 || b == 0.0 {
            (raw, 1.0)
        } else {
            let shift = 2.0_f64.powi(if raw.is_infinite() { -128 } else { 128 });
            (combine(a * shift), shift)
        };
        // Evaluate each equivalent directly from the operands. Passing
        // through rounded minutes can turn an exact 80 s into ≈ 80 s.
        let value_for = |to: &Unit| {
            let (numerator, denominator) = scales(&left, &right, to);
            let value = amount * ((numerator / denominator) / shift);
            if value >= f64::MAX {
                return upper_limit(a, b, multiply, numerator, denominator);
            }
            if !value.is_finite() || (value == 0.0 && a != 0.0 && b != 0.0) {
                return Err("Result out of range");
            }
            Ok(value)
        };
        let value = value_for(&target)?;
        let details = explain.then(|| {
            let mut lines = vec![
                format!("{} {}", format_conversion(a), left.symbol),
                format!(
                    "{} {} {}",
                    if multiply { "×" } else { "÷" },
                    format_conversion(b),
                    right.symbol
                ),
            ];
            super::append_equivalents(&mut lines, target.symbol, &target, value_for);
            CalculationDetails {
                heading,
                caption: if travel {
                    "Distance = speed × time"
                } else {
                    "Constant rate, no overhead"
                }
                .into(),
                lines,
            }
        });
        Ok((
            QueryMode::Conversion {
                value,
                unit: target.symbol,
            },
            details,
        ))
    }
}

// Keep numerator and denominator separate until the last division.
// Travel uses tenths of a millimetre, milliseconds and distance per
// hour. All supported lengths and speeds are integral in these units,
// including inches, mph and knots. This also avoids an extra rounding
// when dividing e.g. a distance in kilometres by a speed in km/h.
fn scales(left: &Unit, right: &Unit, to: &Unit) -> (f64, f64) {
    use Dimension::*;
    const HOUR_MS: f64 = 3_600_000.;
    let length = |u: &Unit| (u.scale * 10_000.).round();
    let speed = |u: &Unit| (u.scale * 36_000_000.).round();
    let millis = |u: &Unit| u.scale * 1000.;
    match to.dimension {
        Length => (speed(left) * millis(right), HOUR_MS * length(to)),
        Speed => (length(left) * HOUR_MS, millis(right) * speed(to)),
        Time if right.dimension == Speed => (length(left) * HOUR_MS, speed(right) * millis(to)),
        Storage => (left.scale * millis(right), to.scale * 1000.),
        _ => (left.scale * 1000., (right.scale * 1000.) * to.scale),
    }
}

// Compare to the overflow midpoint (1 - 2^-54) * 2^1024 only at the
// upper limit. Keep the residual of the scaled product or quotient.
fn upper_limit(
    a: f64,
    b: f64,
    multiply: bool,
    numerator: f64,
    denominator: f64,
) -> Result<f64, &'static str> {
    let x = a * 2.0_f64.powi(-128);
    let (amount, residual) = if multiply {
        let product = x * b;
        (product, x.mul_add(b, -product))
    } else {
        let quotient = x / b;
        let remainder = (-quotient).mul_add(b, x);
        (quotient, remainder / b)
    };
    let bound = denominator * 2.0_f64.powi(1024 - 128);
    let difference = amount.mul_add(numerator, -bound) + residual * numerator;
    if difference < -bound * 2.0_f64.powi(-54) {
        Ok(f64::MAX)
    } else {
        Err("Result out of range")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{parse_for_panel, parse_query};

    #[test]
    fn rates_keep_bit_byte_and_binary_prefixes_distinct() {
        for (query, number, symbol) in [
            ("1 Mbit to B", "125000", "B"),
            ("1 B to bits", "8", "bit"),
            ("1 byte 4 bits to B", "1.5", "B"),
            ("1 B/s to bps", "8", "bps"),
            ("8 Mbps to MB/s", "1", "MB/s"),
            ("1 MBps to Mbps", "8", "Mbps"),
            ("1 Gbit/s in MB/s", "125", "MB/s"),
            ("1 MiB/s to Mb/s", "8.388608", "Mbps"),
            ("１２０兆比特每秒转兆字节每秒", "15", "MB/s"),
            ("８０００比特／秒转ＫＢ／ｓ", "1", "kB/s"),
            ("1 GiB/s -> MiB/s", "1024", "MiB/s"),
            ("1 TB/s → Gbps", "8000", "Gbps"),
            ("1 GB at 100 Mbps to s", "80", "s"),
            ("1 GiB at 100 Mbps to s", "85.89934592", "s"),
            ("2 GiB 256 MiB at 8 MiB/s in min", "4.8", "min"),
            ("1 GB over 1min 20s to Mbps", "100", "Mbps"),
            ("＝１吉字节用时８０秒转兆比特每秒", "100", "Mbps"),
            ("２ＧｉＢ按１６ＭｉＢ／ｓ转秒", "128", "s"),
            ("８兆比特每秒持续１分３０秒转兆字节", "90", "MB"),
            ("2^4 MiB/s for (2+1) min to GiB", "2.8125", "GiB"),
            ("(1+1) GB at sqrt(64) Mbps to s", "2000", "s"),
            ("1e308 TB at 1e308 TB/s to s", "1", "s"),
            ("0 B at 1 bps to ms", "0", "ms"),
            ("5 Mbps for 0 s to MB", "0", "MB"),
        ] {
            let (mode, details) = parse_for_panel(query);
            assert_eq!(mode, parse_query(query));
            let QueryMode::Conversion { value, unit } = mode else {
                panic!("expected conversion for {query}")
            };
            assert_eq!(
                (format_conversion(value).as_str(), unit),
                (number, symbol),
                "{query}"
            );
            assert!(details.unwrap().lines.len() <= 4);
        }
    }

    #[test]
    fn journeys_use_compatible_lengths_speeds_and_durations() {
        for (query, expected, unit, heading) in [
            ("150 km at 60 km/h to min", "150", "min", "Travel time"),
            ("1 mi at 60 mph to s", "60", "s", "Travel time"),
            ("1 km 500 m at 5 m/s in min", "5", "min", "Travel time"),
            ("１８５２米按１节转秒", "3600", "s", "Travel time"),
            ("90 km/h for 1h30min to km", "135", "km", "Distance"),
            ("1 ft/s for 250ms to in", "3", "in", "Distance"),
            ("2 mph for 30min to m", "1609.344", "m", "Distance"),
            (
                "８０公里每小时持续１小时１５分转公里",
                "100",
                "km",
                "Distance",
            ),
            ("5 km over 25min to km/h", "12", "km/h", "Average speed"),
            (
                "＝５公里用时２５分钟转公里／小时",
                "12",
                "km/h",
                "Average speed",
            ),
            ("(1+2) mi over 1h30min to mph", "2", "mph", "Average speed"),
            ("0 m over 1 ms to kn", "0", "kn", "Average speed"),
            ("1e308 m at 1e308 m/s to s", "1", "s", "Travel time"),
            ("1e308 m/s for 1000ms to m", "1e308", "m", "Distance"),
        ] {
            let (mode, details) = parse_for_panel(query);
            assert_eq!(mode, parse_query(query));
            let QueryMode::Conversion {
                value,
                unit: symbol,
            } = mode
            else {
                panic!("expected conversion for {query}: {mode:?}");
            };
            assert_eq!(format_conversion(value), expected, "{query}");
            assert_eq!(unit, symbol);
            let details = details.unwrap();
            assert_eq!(details.heading, heading);
            assert_eq!(details.caption, "Distance = speed × time");
        }
        let (_, details) = parse_for_panel("avg(60,120) km/h for 1h30min to km");
        assert_eq!(
            details.unwrap().lines[..3],
            ["90 km/h", "× 1.5 h", "= 135000 m"]
        );
    }

    #[test]
    fn invalid_journeys_never_mix_data_with_distance_or_copy_partial_results() {
        for query in [
            "1 km at 0 mph to s",
            "1 mi at 3 MB/s to h",
            "1 GB at 2 m/s to min",
            "5 km over 0min to km/h",
            "5 km over 1h to Mbps",
            "100 MB over 1s to mph",
            "1 km/h for 2 min to MB",
            "5 Mbps for 1 min to m",
            "1 km for 1h to mph",
            "-1 m at 1 m/s to s",
            "1 m/s for -1h to km",
            "1 ft/s for 1 h 1 h to ft",
            "5 km over 20 to mph",
            "1 m at 1 m/s at 1 m/s to s",
            "1 km at mph to s",
            "1e308 km over 1e-308s to mph",
            "1e-300 mm at 1e300 mph to wk",
        ] {
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
            assert!(
                matches!(
                    parse_query(&format!("={query}")),
                    QueryMode::CalculatorHint(_)
                ),
                "{query}"
            );
        }
        assert!(matches!(
            parse_query("apps:5 km over 25min to km/h"),
            QueryMode::Apps(_)
        ));
    }

    #[test]
    fn transfer_scales_preserve_representable_extreme_results() {
        for (query, expected) in [
            ("1e308 B/s for 1e3 ms to B", "1e308"),
            ("1e308 B over 0.25s to GB/s", "4e299"),
            ("1e-300 TB/s for 3e-24 wk to bit", "1.45152e-305"),
            ("1e-300 TB at 1e24 bps to ms", "8e-309"),
        ] {
            let QueryMode::Conversion { value, .. } = parse_query(query) else {
                panic!("expected conversion for {query}");
            };
            assert_eq!(format_conversion(value), expected, "{query}");
        }
        // Cancel the unit factor exactly, then use a rounded duration
        // just above the overflow midpoint. Both start at f64::MAX.
        let max = "1.7976931348623157e308 bps";
        assert_eq!(
            parse_query(&format!("{max} for 8e15 ms to TB")),
            QueryMode::Conversion {
                value: f64::MAX,
                unit: "TB"
            }
        );
        assert!(matches!(
            parse_query(&format!("={max} for 133333.33333333334 min to MB")),
            QueryMode::CalculatorHint(_)
        ));
    }

    #[test]
    fn transfer_explanation_uses_the_same_inputs_and_unrounded_result() {
        let (_, details) = parse_for_panel("1 GB at 100 Mbps to min");
        let details = details.unwrap();
        assert_eq!(details.heading, "Transfer time");
        assert_eq!(details.lines[0..3], ["1 GB", "÷ 100 Mbps", "= 80 s"]);
        let (_, details) = parse_for_panel("8 Mbps for 1min30s to MB");
        assert_eq!(details.unwrap().lines[..2], ["8 Mbps", "× 1.5 min"]);
    }

    #[test]
    fn invalid_transfers_never_offer_partial_answers() {
        for query in [
            "10 Mb to B",
            "10 mbps to MB/s",
            "10 MB/s to MB",
            "8 Mbps to km/h",
            "10 MB/s/s to Mbps",
            "8 MBpsps to B/s",
            "1 kbitps to bps",
            "1 MB at 0 Mbps to s",
            "1 MB over 0s to Mbps",
            "1 MB at 1 MB to s",
            "1 Mbps for 1s to s",
            "1 GB at 1 km/h to h",
            "1 GB at 1 B/s to B",
            "-1 GB at 1 MB/s to s",
            "1 GB at -8 Mbps to min",
            "1 GB over -1h to Mbps",
            "1 MB at 2* MB/s to s",
            "2 GB at 4 Mbps at 1 Mbps to h",
            "1 Mbps for 2h30 to MB",
            "1 TB over 1s 2h to Gbps",
            "1 B at Mbps to s",
            "1 B at 1e308 Tbps to wk",
            "1e-325 GB at 1 Mbps to s",
            "1e308 TB over 1e-308 s to bps",
        ] {
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
            assert!(
                matches!(
                    parse_query(&format!("={query}")),
                    QueryMode::CalculatorHint(_)
                ),
                "{query}"
            );
        }
        assert!(matches!(
            parse_query("apps:1 GB at 100 Mbps to s"),
            QueryMode::Apps(_)
        ));
    }
}
