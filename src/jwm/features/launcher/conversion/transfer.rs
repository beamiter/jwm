//! Transfer estimates use byte counts, bytes per second and seconds.
//! There is no network access or implicit choice of line speed.

use super::super::{format_conversion, tokenize};
use super::{CalculationDetails, Dimension, QueryMode, Tokens, UNITS, Unit, quantity};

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

pub(super) struct Transfer<'a> {
    first: &'a str,
    second: &'a str,
    left: Dimension,
    right: Dimension,
    heading: &'static str,
}

impl<'a> Transfer<'a> {
    pub(super) fn parse(text: &'a str, target: Dimension) -> Option<Self> {
        use Dimension::*;
        let (separator, chinese, left, right, heading) = match target {
            Time => (" at ", "按", Storage, DataRate, "Transfer time"),
            Storage => (" for ", "持续", DataRate, Time, "Transferred data"),
            DataRate => (" over ", "用时", Storage, Time, "Average data rate"),
            _ => return None,
        };
        let (first, second) = text
            .split_once(separator)
            .or_else(|| text.split_once(chinese))?;
        Some(Self {
            first,
            second: second.trim(),
            left,
            right,
            heading,
        })
    }

    pub(super) fn solve(
        self,
        start: usize,
        tokens: Tokens,
        target: Unit,
        explain: bool,
    ) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
        let (a, left) = quantity(self.first, start, tokens, self.left)?;
        let (tokens, start) = tokenize(self.second).ok_or(UNITS)?;
        let (b, right) = quantity(self.second, start, tokens, self.right)?;
        let multiply = target.dimension == Dimension::Storage;
        if a < 0.0 || b < 0.0 || (!multiply && b == 0.0) {
            return Err("Check transfer size, rate and duration");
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
            let scale = if multiply {
                left.scale * right.scale / to.scale
            } else {
                left.scale / (right.scale * to.scale)
            };
            let value = amount * (scale / shift);
            if value >= f64::MAX {
                return upper_limit(a, b, &left, &right, to);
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
                heading: self.heading,
                caption: "Constant rate, no overhead".into(),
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

// Rounding the quantity and the unit ratio separately can put a result
// on the wrong side of the last finite float. Only at that boundary,
// compare to the overflow midpoint (1 - 2^-54) * 2^1024. Scale both
// sides down by 2^128 and keep the residual of the product or quotient.
fn upper_limit(a: f64, b: f64, left: &Unit, right: &Unit, to: &Unit) -> Result<f64, &'static str> {
    let x = a * 2.0_f64.powi(-128);
    // Express time in milliseconds so the ratio has binary-exact terms.
    let (amount, residual, numerator, denominator) = if to.dimension == Dimension::Storage {
        let product = x * b;
        let rate_time = left.scale * (right.scale * 1000.0);
        (
            product,
            x.mul_add(b, -product),
            rate_time,
            to.scale * 1000.0,
        )
    } else {
        let quotient = x / b;
        let remainder = (-quotient).mul_add(b, x);
        let rate_time = (right.scale * 1000.0) * to.scale;
        (quotient, remainder / b, left.scale * 1000.0, rate_time)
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
