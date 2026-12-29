//! Exact, local integer conversions. Keep the prefix explicit so that
//! application names and the calculator's `x` multiplication keep working.
use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_text};

const EXAMPLE: &str = "Try base: 255 to hex or base: 0xFF to dec";
const INVALID: &str = "Check the digits and separators for this base";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    Binary = 2,
    Octal = 8,
    Decimal = 10,
    Hex = 16,
}

impl Base {
    fn name(self) -> &'static str {
        match self {
            Self::Binary => "Binary",
            Self::Octal => "Octal",
            Self::Decimal => "Decimal",
            Self::Hex => "Hexadecimal",
        }
    }

    fn literal(self, magnitude: u64, negative: bool) -> String {
        let sign = if negative && magnitude != 0 { "-" } else { "" };
        match self {
            Self::Binary => format!("{sign}{magnitude:#b}"),
            Self::Octal => format!("{sign}{magnitude:#o}"),
            Self::Decimal => format!("{sign}{magnitude}"),
            Self::Hex => format!("{sign}0x{magnitude:X}"),
        }
    }
}

pub(super) fn parse(query: &str, explain: bool) -> Option<(QueryMode, Option<CalculationDetails>)> {
    let (prefix, text) = query.split_once([':', '：'])?;
    if !prefix.eq_ignore_ascii_case("base") && prefix != "进制" {
        return None;
    }
    Some(match convert(text.trim(), explain) {
        Ok(result) => result,
        Err(reason) => (QueryMode::CalculatorHint(reason), None),
    })
}

fn convert(
    text: &str,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    use Base::*;
    if text.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Err("Base query too long");
    }
    let text = math_text(text).to_ascii_lowercase();
    let (number, target) = [" to ", "->", "→", "转"]
        .into_iter()
        .find_map(|sep| text.split_once(sep))
        .ok_or(EXAMPLE)?;
    let to = match target.trim() {
        "2" | "bin" | "binary" | "二进制" => Binary,
        "8" | "oct" | "octal" | "八进制" => Octal,
        "10" | "dec" | "decimal" | "十进制" => Decimal,
        "16" | "hex" | "hexadecimal" | "十六进制" => Hex,
        _ => return Err(EXAMPLE),
    };
    let number = number.trim_end();
    let negative = number.starts_with('-');
    let unsigned = number.strip_prefix(['+', '-']).unwrap_or(number);
    let (from, digits) = if let Some(tail) = unsigned.strip_prefix("0x") {
        (Hex, tail)
    } else if let Some(tail) = unsigned.strip_prefix("0b") {
        (Binary, tail)
    } else if let Some(tail) = unsigned.strip_prefix("0o") {
        (Octal, tail)
    } else {
        (Decimal, unsigned)
    };
    // Allow a single underscore between digits. Accumulate the magnitude
    // directly so an input above 2^53 never passes through f64.
    let mut magnitude = 0_u64;
    let mut after_digit = false;
    for ch in digits.chars() {
        if ch == '_' && after_digit {
            after_digit = false;
            continue;
        }
        let digit = ch.to_digit(from as u32).ok_or(INVALID)?;
        magnitude = magnitude
            .checked_mul(from as u64)
            .and_then(|n| n.checked_add(u64::from(digit)))
            .ok_or("Magnitude exceeds 64 bits")?;
        after_digit = true;
    }
    if !after_digit {
        return Err(INVALID);
    }
    let details = explain.then(|| {
        let mut lines = Vec::with_capacity(4);
        for base in [Decimal, Hex, Octal, Binary] {
            if base == to {
                continue;
            }
            let mut literal = base.literal(magnitude, negative);
            // Keep up to 32 bits on each line of the read-only detail.
            if base == Binary && magnitude > u64::from(u32::MAX) {
                let low = literal.split_off(literal.len() - 32);
                lines.push(literal);
                lines.push(low);
            } else {
                lines.push(literal);
            }
        }
        CalculationDetails {
            heading: "Number bases",
            caption: format!("{} → {}", from.name(), to.name()),
            lines,
        }
    });
    Ok((QueryMode::Radix(to.literal(magnitude, negative)), details))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{parse_for_panel, parse_query};

    #[test]
    fn radix_answers_are_exact_and_round_trip_with_the_prefix() {
        for (input, expected) in [
            ("base: 255 to hex", "0xFF"),
            ("base: 0XfF to binary", "0b11111111"),
            ("base: 0o755 to dec", "493"),
            ("base: 0755 to dec", "755"),
            ("BASE: +0B1010_0101 -> OCT", "0o245"),
            ("base: 0o7_55 → 16", "0x1ED"),
            ("进制：２５５转十六进制", "0xFF"),
            ("进制：−０ｘＦＦ转十进制", "-255"),
            ("进制：０ｂ１１１１转八进制", "0o17"),
            ("进制：－５转二进制", "-0b101"),
            ("base: -0x0 to octal", "0o0"),
            ("base: 9_007_199_254_740_993 to hex", "0x20000000000001"),
            (
                "base: 0xFFFF_FFFF_FFFF_FFFF to decimal",
                "18446744073709551615",
            ),
        ] {
            let (answer, details) = parse_for_panel(input);
            assert_eq!(answer, QueryMode::Radix(expected.into()), "{input}");
            assert_eq!(answer, parse_query(input));
            assert_eq!(details.unwrap().heading, "Number bases");
        }
        for magnitude in [
            0,
            1,
            255,
            u64::from(u32::MAX),
            1 << 53,
            (1 << 53) + 1,
            u64::MAX,
        ] {
            for sign in ["", "-"] {
                for base in ["2", "8", "10", "16"] {
                    let query = format!("base: {sign}{magnitude} to {base}");
                    let (QueryMode::Radix(literal), Some(details)) = parse_for_panel(&query) else {
                        panic!("missing result for {query}");
                    };
                    let decimal = Base::Decimal.literal(magnitude, sign == "-");
                    assert_eq!(
                        parse_query(&format!("base: {literal} to dec")),
                        QueryMode::Radix(decimal)
                    );
                    assert!((3..=4).contains(&details.lines.len()));
                }
            }
        }
        let (_, details) = parse_for_panel("base: 0xFF to dec");
        let details = details.unwrap();
        assert_eq!(details.caption, "Hexadecimal → Decimal");
        assert_eq!(details.lines, ["0xFF", "0o377", "0b11111111"]);
    }

    #[test]
    fn partial_literals_and_overflow_never_offer_a_copy() {
        for text in [
            "",
            "0xFF",
            "1 to",
            "0b to hex",
            "0xG to bin",
            "0b102 to dec",
            "0o8 to hex",
            "0x_FF to dec",
            "+_1 to dec",
            "_42 to dec",
            "2__3 to oct",
            "0b1_ to dec",
            "- 7 to oct",
            "--1 to hex",
            "1+2 to oct",
            "1 2 to hex",
            "1.2 to bin",
            "1e3 to dec",
            "1 to 3",
            "1 to hex extra",
            "1 to 2 to 16",
            "18446744073709551616 to hex",
            "-0x10000000000000000 to dec",
            "1转十六进制后缀",
            "12\n34 to hex",
        ] {
            let query = format!("base: {text}");
            assert!(
                matches!(
                    parse_for_panel(&query),
                    (QueryMode::CalculatorHint(_), None)
                ),
                "{text}"
            );
        }
        let max = format!("base: {}1 to hex", "0".repeat(MAX_EXPRESSION_CHARS - 8));
        assert_eq!(parse_query(&max), QueryMode::Radix("0x1".into()));
        assert!(matches!(
            parse_query(&max.replace("1 to", "01 to")),
            QueryMode::CalculatorHint(_)
        ));
    }

    #[test]
    fn only_explicit_base_queries_select_integer_conversion() {
        assert_eq!(
            parse_query("apps:base: 1 to hex"),
            QueryMode::Apps("base: 1 to hex".into())
        );
        assert_eq!(
            parse_query("/base: 1 to hex"),
            QueryMode::Windows("base: 1 to hex".into())
        );
        assert_eq!(parse_query("2x3"), QueryMode::Answer(6.0));
        for query in ["255 to hex", "base16", "0xFF to dec", "> base: 1 to hex"] {
            assert!(
                matches!(parse_query(query), QueryMode::Search(_)),
                "{query}"
            );
        }
    }
}
