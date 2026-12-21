//! Local, bounded unit conversions for the launcher. Reuse the arithmetic
//! parser for the quantity and require a complete, compatible pair of units.

use super::{MAX_EXPRESSION_CHARS, QueryMode, evaluate_quantity, math_char};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dimension {
    Length,
    Mass,
    Time,
    Storage,
    Temperature,
}

struct Unit {
    dimension: Dimension,
    symbol: &'static str,
    scale: f64,
}

fn unit(name: &str) -> Option<Unit> {
    use Dimension::*;
    // Factors relative to metres, grams, seconds and bytes. Preserve the
    // capital B so a bit quantity like "Mb" never becomes megabytes.
    let (dimension, symbol, scale) = match name {
        "mm" | "毫米" => (Length, "mm", 0.001),
        "cm" | "厘米" => (Length, "cm", 0.01),
        "m" | "meter" | "meters" | "metre" | "metres" | "米" => (Length, "m", 1.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "千米" | "公里" => {
            (Length, "km", 1000.0)
        }
        "in" | "inch" | "inches" | "英寸" => (Length, "in", 0.0254),
        "ft" | "foot" | "feet" | "英尺" => (Length, "ft", 0.3048),
        "yd" | "码" => (Length, "yd", 0.9144),
        "mi" | "mile" | "miles" | "英里" => (Length, "mi", 1609.344),
        "mg" | "毫克" => (Mass, "mg", 0.001),
        "g" | "克" => (Mass, "g", 1.0),
        "kg" | "kilogram" | "kilograms" | "公斤" | "千克" => (Mass, "kg", 1000.0),
        "lb" | "lbs" | "pound" | "pounds" | "磅" => (Mass, "lb", 453.59237),
        "oz" | "盎司" => (Mass, "oz", 28.349523125),
        "ms" | "毫秒" => (Time, "ms", 0.001),
        "s" | "sec" | "second" | "seconds" | "秒" => (Time, "s", 1.0),
        "min" | "minute" | "minutes" | "分钟" => (Time, "min", 60.0),
        "h" | "hr" | "hour" | "hours" | "小时" => (Time, "h", 3600.0),
        "d" | "day" | "days" | "天" => (Time, "d", 86400.0),
        "B" | "byte" | "bytes" | "字节" => (Storage, "B", 1.0),
        "kB" | "KB" => (Storage, "kB", 1e3),
        "MB" => (Storage, "MB", 1e6),
        "GB" => (Storage, "GB", 1e9),
        "TB" => (Storage, "TB", 1e12),
        "KiB" => (Storage, "KiB", 1024.0),
        "MiB" => (Storage, "MiB", 1_048_576.0),
        "GiB" => (Storage, "GiB", 1_073_741_824.0),
        "TiB" => (Storage, "TiB", 1_099_511_627_776.0),
        "C" | "c" | "°C" | "°c" | "℃" | "摄氏度" => (Temperature, "°C", 1.0),
        "F" | "f" | "°F" | "°f" | "℉" | "华氏度" => (Temperature, "°F", 1.8),
        "K" | "开尔文" => (Temperature, "K", 1.0),
        _ => return None,
    };
    Some(Unit {
        dimension,
        symbol,
        scale,
    })
}

impl Unit {
    fn temperature_offset(&self) -> f64 {
        match self.symbol {
            "°F" => 32.0,
            "K" => 273.15,
            _ => 0.0,
        }
    }
}

const EXAMPLE: &str = "Try 2 * 3 or 5 km to mi";
const UNITS: &str = "Use compatible units, e.g. 5 km to mi";

fn convert(text: &str) -> Result<QueryMode, &'static str> {
    // Limit normalization and all subsequent scans, including incomplete input.
    if text.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Err(EXAMPLE);
    }
    let normalized: String = text
        .chars()
        .map(|ch| {
            if ch.is_whitespace() {
                ' '
            } else {
                math_char(ch)
            }
        })
        .collect();
    let (quantity, destination) = [" to ", "→", "->", "转", " in "]
        .iter()
        .find_map(|separator| normalized.rsplit_once(*separator))
        .ok_or(EXAMPLE)?;
    // A complete arithmetic expression ends with an ASCII digit, ')' or '.'.
    // This also handles "1e-3km" without treating e as part of the unit.
    let end = quantity
        .rfind(|c: char| c.is_ascii_digit() || matches!(c, ')' | '.'))
        .ok_or(EXAMPLE)?;
    let (expression, name) = quantity.split_at(end + 1);
    let from = unit(name.trim()).ok_or(UNITS)?;
    let to = unit(destination.trim()).ok_or(UNITS)?;
    if from.dimension != to.dimension {
        return Err(UNITS);
    }
    let input = evaluate_quantity(expression, false).ok_or(EXAMPLE)?;
    let value = if from.dimension == Dimension::Temperature {
        let celsius = (input - from.temperature_offset()) / from.scale;
        if celsius < -273.15 || (from.symbol == "K" && input < 0.0) {
            return Err("Temperature below absolute zero");
        }
        if from.symbol == to.symbol {
            input
        } else {
            celsius * to.scale + to.temperature_offset()
        }
    } else {
        // Divide the scales first so a representable answer does not
        // overflow while passing through the common base unit.
        input * (from.scale / to.scale)
    };
    if !value.is_finite()
        || (from.dimension != Dimension::Temperature && input != 0.0 && value == 0.0)
    {
        return Err("Result out of range");
    }
    Ok(QueryMode::Conversion {
        value,
        unit: to.symbol,
    })
}

pub(super) fn parse(query: &str) -> Option<QueryMode> {
    let explicit = query.starts_with(['=', '＝']);
    let text = query.trim_start_matches(['=', '＝']).trim_start();
    // Most launcher input is an application name. Avoid allocating a second
    // normalized buffer unless the query can begin with a quantity.
    if !explicit
        && !text
            .chars()
            .next()
            .map(math_char)
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | '('))
    {
        return None;
    }
    match convert(text) {
        Ok(converted) => Some(converted),
        Err(message) if explicit => Some(QueryMode::CalculatorHint(message)),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{format_conversion, parse_query};

    #[test]
    fn conversions_share_arithmetic_and_accept_ime_input() {
        for (query, number, symbol) in [
            ("1 mi to km", "1.609344", "km"),
            ("12 in in ft", "1", "ft"),
            ("1 in -> cm", "2.54", "cm"),
            ("6 feet to in", "72", "in"),
            ("2 hours in minutes", "120", "min"),
            ("=(4+8)*2 in to cm", "60.96", "cm"),
            ("＝（２＋３）×４公里转米", "20000", "m"),
            ("１Ｅ−３ｋｍ　ｔｏ　ｃｍ", "100", "cm"),
            (".5h in min", "30", "min"),
            ("=1e-3s → ms", "1", "ms"),
            ("2 lb to g", "907.18474", "g"),
            ("2^10 MiB to GiB", "1", "GiB"),
            ("1 MB to B", "1000000", "B"),
            ("1 MiB to 字节", "1048576", "B"),
            ("1 B to TiB", "9.0949470177293e-13", "TiB"),
            ("149 B to TB", "1.49e-10", "TB"),
            ("1 B to GiB", "9.3132257461548e-10", "GiB"),
            ("1000 mi to in", "63360000", "in"),
            ("100 TB to B", "100000000000000", "B"),
        ] {
            let QueryMode::Conversion { value, unit } = parse_query(query) else {
                panic!("expected conversion for {query}");
            };
            assert_eq!(
                (format_conversion(value).as_str(), unit),
                (number, symbol),
                "{query}"
            );
        }
    }

    #[test]
    fn absolute_temperatures_respect_offsets_and_physical_limits() {
        for (query, number) in [
            ("-40 C to F", "-40"),
            ("212 °F to °C", "100"),
            ("＝９８．６℉转摄氏度", "37"),
            ("0 K to F", "-459.67"),
            ("-459.67F to K", "0"),
            ("-273.15 ℃ to K", "0"),
            ("1e-17 K to K", "1e-17"),
        ] {
            let QueryMode::Conversion { value, .. } = parse_query(query) else {
                panic!("expected conversion for {query}");
            };
            assert_eq!(format_conversion(value), number, "{query}");
        }
        for query in [
            "=-273.16 C to K",
            "=-0.01K to C",
            "=-1e-17K to F",
            "=-460F to C",
        ] {
            assert_eq!(
                parse_query(query),
                QueryMode::CalculatorHint("Temperature below absolute zero")
            );
        }
    }

    #[test]
    fn reject_malformed_cross_dimension_and_non_finite_inputs() {
        for input in [
            "1/0 h to s",
            "1e308 TB to B",
            "1e-320 B to TiB",
            "5 m to s",
            "10 Mb to B",
            "10 m to kg",
            "5km to",
            "(1+2 kg to g",
            "5km to mi extra",
            "5 km to m to cm",
            "1 m + 1 m to cm",
            "0/0",
            "editor report",
        ] {
            assert!(
                matches!(
                    parse_query(&format!("={input}")),
                    QueryMode::CalculatorHint(_)
                ),
                "{input}"
            );
            assert!(
                matches!(parse_query(input), QueryMode::Search(_)),
                "{input}"
            );
        }
        let oversized = format!("={}2 km to mi", "-".repeat(MAX_EXPRESSION_CHARS));
        assert!(matches!(
            parse_query(&oversized),
            QueryMode::CalculatorHint(_)
        ));
    }

    #[test]
    fn providers_and_commands_keep_their_original_intent() {
        assert_eq!(
            parse_query("apps:1 km to m"),
            QueryMode::Apps("1 km to m".into())
        );
        assert_eq!(
            parse_query("/1 km to m"),
            QueryMode::Windows("1 km to m".into())
        );
        for text in ["> 1 km to m", "editor 1 km to m", "2 km", "42", "1e3"] {
            assert_eq!(parse_query(text), QueryMode::Search(text.to_string()));
        }
        assert_eq!(parse_query("=1+2*3"), QueryMode::Answer(7.0));
    }
}
