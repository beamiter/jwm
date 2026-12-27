//! Local, bounded unit conversions for the launcher. Reuse the arithmetic
//! parser for the quantity and require a complete, compatible pair of units.

use super::{
    CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, can_start_quantity, evaluate_quantity,
    math_text,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dimension {
    Length,
    Area,
    Volume,
    Speed,
    Mass,
    Time,
    Storage,
    Temperature,
}

// Derive square and cubic measures from the same definitions as lengths.
// Restrict powers to lengths so e.g. "ms2" never means square metres.
fn spatial_unit(name: &str) -> Option<(Dimension, &'static str, f64)> {
    let (power, base) = if let Some(base) = name
        .strip_suffix("^2")
        .or_else(|| name.strip_suffix(['2', '²']))
        .or_else(|| name.strip_prefix("平方"))
        .or_else(|| name.strip_prefix("square "))
        .or_else(|| name.strip_prefix("sq "))
        .or_else(|| name.strip_prefix("sq. "))
    {
        (2, base)
    } else if let Some(base) = name
        .strip_suffix("^3")
        .or_else(|| name.strip_suffix(['3', '³']))
        .or_else(|| name.strip_prefix("立方"))
        .or_else(|| name.strip_prefix("cubic "))
        .or_else(|| name.strip_prefix("cu "))
        .or_else(|| name.strip_prefix("cu. "))
    {
        (3, base)
    } else {
        (1, name)
    };
    let (metres, length, area, volume) = match base {
        "mm" | "毫米" => (0.001, "mm", "mm²", "mm³"),
        "cm" | "厘米" => (0.01, "cm", "cm²", "cm³"),
        "m" | "meter" | "meters" | "metre" | "metres" | "米" => (1.0, "m", "m²", "m³"),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "千米" | "公里" => {
            (1000.0, "km", "km²", "km³")
        }
        "in" | "inch" | "inches" | "英寸" => (0.0254, "in", "in²", "in³"),
        "ft" | "foot" | "feet" | "英尺" => (0.3048, "ft", "ft²", "ft³"),
        "yd" | "yard" | "yards" | "码" => (0.9144, "yd", "yd²", "yd³"),
        "mi" | "mile" | "miles" | "英里" => (1609.344, "mi", "mi²", "mi³"),
        _ => return None,
    };
    Some(match power {
        2 => (Dimension::Area, area, metres * metres),
        3 => (Dimension::Volume, volume, metres * metres * metres),
        _ => (Dimension::Length, length, metres),
    })
}

struct Unit {
    dimension: Dimension,
    symbol: &'static str,
    scale: f64,
}

fn unit(name: &str) -> Option<Unit> {
    use Dimension::*;
    const US_GALLON: f64 = 0.003785411784;
    const IMPERIAL_GALLON: f64 = 0.00454609;
    // Use m², m³ and m/s for area, volume and speed. Preserve the capital
    // B so a bit quantity like "Mb" never becomes megabytes.
    let (dimension, symbol, scale) = match name {
        "㎡" | "平米" => (Area, "m²", 1.0),
        "ha" | "hectare" | "hectares" | "公顷" => (Area, "ha", 10_000.0),
        "亩" | "市亩" => (Area, "亩", 10_000.0 / 15.0),
        "ac" | "acre" | "acres" | "英亩" => (Area, "acre", 4046.8564224),
        "㎥" => (Volume, "m³", 1.0),
        "L" | "l" | "liter" | "liters" | "litre" | "litres" | "升" => (Volume, "L", 0.001),
        "mL" | "ml" | "milliliter" | "milliliters" | "millilitre" | "millilitres" | "毫升"
        | "cc" => (Volume, "mL", 1e-6),
        "cL" | "cl" | "厘升" => (Volume, "cL", 1e-5),
        "dL" | "dl" | "分升" => (Volume, "dL", 1e-4),
        "µL" | "μL" | "uL" | "微升" => (Volume, "µL", 1e-9),
        // Unqualified gallons and fluid ounces have multiple definitions.
        "US gal" | "us gal" | "US gallon" | "US gallons" | "us gallon" | "us gallons"
        | "美制加仑" => (Volume, "US gal", US_GALLON),
        "imp gal" | "imperial gallon" | "imperial gallons" | "英制加仑" => {
            (Volume, "imp gal", IMPERIAL_GALLON)
        }
        "US fl oz" | "us fl oz" | "美制液量盎司" => (Volume, "US fl oz", US_GALLON / 128.0),
        "imp fl oz" | "英制液量盎司" => (Volume, "imp fl oz", IMPERIAL_GALLON / 160.0),
        "m/s" | "meter per second" | "meters per second" | "metre per second"
        | "metres per second" | "米/秒" | "米每秒" => (Speed, "m/s", 1.0),
        "km/h"
        | "kmh"
        | "kph"
        | "kilometer per hour"
        | "kilometers per hour"
        | "kilometre per hour"
        | "kilometres per hour"
        | "公里/小时"
        | "公里每小时"
        | "千米/小时"
        | "千米每小时" => (Speed, "km/h", 1000.0 / 3600.0),
        "mph" | "mi/h" | "mile per hour" | "miles per hour" | "英里/小时" | "英里每小时" => {
            (Speed, "mph", 1609.344 / 3600.0)
        }
        "ft/s" | "foot per second" | "feet per second" | "英尺/秒" | "英尺每秒" => {
            (Speed, "ft/s", 0.3048)
        }
        "kn" | "kt" | "knot" | "knots" | "节" | "海里/小时" => (Speed, "kn", 1852.0 / 3600.0),
        "mg" | "毫克" => (Mass, "mg", 0.001),
        "g" | "克" => (Mass, "g", 1.0),
        "kg" | "kilogram" | "kilograms" | "公斤" | "千克" => (Mass, "kg", 1000.0),
        "lb" | "lbs" | "pound" | "pounds" | "磅" => (Mass, "lb", 453.59237),
        "oz" | "盎司" => (Mass, "oz", 28.349523125),
        "ms" | "毫秒" => (Time, "ms", 0.001),
        "s" | "sec" | "second" | "seconds" | "秒" => (Time, "s", 1.0),
        "min" | "minute" | "minutes" | "分钟" | "分" => (Time, "min", 60.0),
        "h" | "hr" | "hour" | "hours" | "小时" => (Time, "h", 3600.0),
        "d" | "day" | "days" | "天" => (Time, "d", 86400.0),
        "wk" | "week" | "weeks" | "周" | "星期" => (Time, "wk", 604800.0),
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
        _ => spatial_unit(name)?,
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

fn parse_conversion(text: &str) -> Result<(f64, Unit, Unit), &'static str> {
    // Limit normalization and all subsequent scans, including incomplete input.
    if text.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Err(EXAMPLE);
    }
    let normalized = math_text(text);
    let (quantity, destination) = [" to ", "→", "->", "转", " in "]
        .iter()
        .find_map(|separator| normalized.rsplit_once(*separator))
        .ok_or(EXAMPLE)?;
    // Find the first unit character from the left. A suffix like ft^3 has
    // digits of its own. Keep scientific notation and the 'x' multiplication
    // alias in the expression, then let the arithmetic parser validate it.
    let end = quantity
        .find(|c: char| !c.is_ascii() || (c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E' | 'x')))
        .ok_or(EXAMPLE)?;
    let (expression, name) = quantity.split_at(end);
    let to = unit(destination.trim()).ok_or(UNITS)?;
    // A complete unit always wins, including m2, ft3 and US fl oz. Only
    // try multiple components when the entire suffix isn't a single unit.
    let (input, from) = if let Some(from) = unit(name.trim()) {
        (evaluate_quantity(expression, false).ok_or(EXAMPLE)?, from)
    } else {
        mixed_quantity(quantity.trim(), to.dimension).ok_or(UNITS)?
    };
    Ok((input, from, to))
}

// Accept a descending series of decimal quantities such as 1h30min or
// 5 feet 10 inches. A leading sign applies to the whole series. Operators
// between components would make the scope of a sign ambiguous.
fn mixed_quantity(text: &str, dimension: Dimension) -> Option<(f64, Unit)> {
    use Dimension::*;
    if !matches!(dimension, Length | Mass | Time | Volume | Storage) {
        return None;
    }
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text).trim_start();
    let (mut total, first, mut rest) = component(unsigned, dimension)?;
    if rest.is_empty() {
        return None;
    }
    // Sum in the largest unit for the normal conversion and preview.
    let mut previous_scale = first.scale;
    while !rest.is_empty() {
        let (value, part, tail) = component(rest, dimension)?;
        // Cubing a length can round an equal unit size up by one ULP
        // (cm³ versus mL). Neither spelling may repeat the same size.
        if previous_scale - part.scale <= previous_scale * f64::EPSILON {
            return None;
        }
        total += convert_value(value, &part, &first).ok()?;
        previous_scale = part.scale;
        rest = tail;
    }
    Some((if negative { -total } else { total }, first))
}

fn component(text: &str, dimension: Dimension) -> Option<(f64, Unit, &str)> {
    let end = text.find(|ch: char| !ch.is_ascii_digit() && ch != '.')?;
    let value = text[..end].parse::<f64>().ok()?;
    let suffix = text[end..].trim_start();
    // A digit or dot can also belong to a volume unit (m3, m^3, cu. ft).
    // Stop at the first complete unit of the requested dimension so that
    // "1m3cm to mm" still splits as one metre and three centimetres.
    suffix
        .match_indices(|ch: char| ch.is_ascii_digit() || ch == '.')
        .map(|(at, _)| at)
        .chain(std::iter::once(suffix.len()))
        .find_map(|at| {
            let part = unit(suffix[..at].trim_end())?;
            (part.dimension == dimension).then_some((value, part, &suffix[at..]))
        })
}

fn convert_value(input: f64, from: &Unit, to: &Unit) -> Result<f64, &'static str> {
    if from.dimension != to.dimension {
        return Err(UNITS);
    }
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
    Ok(value)
}

fn convert(
    text: &str,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let (input, from, to) = parse_conversion(text)?;
    let value = convert_value(input, &from, &to)?;
    let mode = QueryMode::Conversion {
        value,
        unit: to.symbol,
    };
    Ok((mode, explain.then(|| equivalents(input, &from, &to))))
}

pub(super) fn parse(query: &str, explain: bool) -> Option<(QueryMode, Option<CalculationDetails>)> {
    let explicit = query.starts_with(['=', '＝']);
    let text = query.trim_start_matches(['=', '＝']).trim_start();
    // Most launcher input is an application name. Avoid allocating a second
    // normalized buffer unless the query can begin with a quantity.
    if !explicit && !can_start_quantity(text) {
        return None;
    }
    match convert(text, explain) {
        Ok(converted) => Some(converted),
        Err(message) if explicit => Some((QueryMode::CalculatorHint(message), None)),
        Err(_) => None,
    }
}

fn equivalents(input: f64, from: &Unit, to: &Unit) -> CalculationDetails {
    let (heading, alternatives): (_, &[&str]) = match to.dimension {
        Dimension::Length => ("Length", &["m", "km", "ft", "mi"]),
        Dimension::Area => ("Area", &["m²", "km²", "ft²"]),
        Dimension::Volume => ("Volume", &["L", "m³", "ml"]),
        Dimension::Speed => ("Speed", &["m/s", "km/h", "mph"]),
        Dimension::Mass => ("Mass", &["kg", "g", "lb"]),
        Dimension::Time => ("Time", &["s", "min", "h"]),
        Dimension::Storage => ("Storage", &["B", "MB", "MiB", "GiB"]),
        Dimension::Temperature => ("Temperature", &["C", "F", "K"]),
    };
    let mut lines = vec![format!(
        "{} {}",
        super::format_conversion(input),
        from.symbol
    )];
    for name in alternatives {
        let Some(other) = unit(name) else { continue };
        if other.symbol == to.symbol || other.symbol == from.symbol {
            continue;
        }
        if let Ok(value) = convert_value(input, from, &other) {
            let rendered = super::format_conversion(value);
            let relation = if rendered.parse::<f64>().ok() == Some(value) {
                "="
            } else {
                "≈"
            };
            lines.push(format!("{relation} {rendered} {}", other.symbol));
        }
        if lines.len() == 4 {
            break;
        }
    }
    CalculationDetails {
        heading,
        caption: "Equivalent values".into(),
        lines,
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
            ("1h30min to s", "5400", "s"),
            ("＝１小时３０分１５秒转秒", "5415", "s"),
            ("-1 h 15 min in min", "-75", "min"),
            ("+1h .5min to s", "3630", "s"),
            ("1wk 2d 3h to h", "219", "h"),
            ("2星期转天", "14", "d"),
            ("5 ft 10 in to cm", "177.8", "cm"),
            ("5 feet 10 inches in cm", "177.8", "cm"),
            ("2米5厘米转毫米", "2050", "mm"),
            ("1lb8oz to g", "680.388555", "g"),
            ("1 L 250 mL to mL", "1250", "mL"),
            ("1m3cm to mm", "1030", "mm"),
            ("1 m3 2 L to L", "1002", "L"),
            ("1 m^3 2 L to L", "1002", "L"),
            ("1 ft3 2 in3 to L", "28.34962072", "L"),
            ("1 cu. ft 2 cu. in to L", "28.34962072", "L"),
            ("1m³2.5cm³→L", "1000.0025", "L"),
            ("1 US gal 4 US fl oz to US fl oz", "132", "US fl oz"),
            ("1GiB512MiB to MiB", "1536", "MiB"),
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
            ("90 km/h to m/s", "25", "m/s"),
            ("＝６０ｍｐｈ转公里／小时", "96.56064", "km/h"),
            ("3x4米每秒转千米每小时", "43.2", "km/h"),
            ("10 knots in kph", "18.52", "km/h"),
            ("1 mile per hour to ft/s", "1.4666666666667", "ft/s"),
            ("1 ft/s in metres per second", "0.3048", "m/s"),
            ("1e-3km2 to m^2", "1000", "m²"),
            ("＝（２＋１）ｆｔ＾２转平方厘米", "2787.0912", "cm²"),
            ("144 sq. in in square feet", "1", "ft²"),
            ("640 acres to mi2", "1", "mi²"),
            ("1 ha to 亩", "15", "亩"),
            ("3市亩转㎡", "2000", "m²"),
            ("2^3 ft^3 to L", "226.534772736", "L"),
            ("1 cubic yard to cu ft", "27", "ft³"),
            ("2.5升转立方厘米", "2500", "cm³"),
            ("1 cm³ in mL", "1", "mL"),
            ("1 mm3 to 微升", "1", "µL"),
            ("1 uL to ㎥", "1e-9", "m³"),
            ("1 US gal to litres", "3.785411784", "L"),
            ("1英制加仑转升", "4.54609", "L"),
            ("1 US gal to US fl oz", "128", "US fl oz"),
            ("1 imp gal to imp fl oz", "160", "imp fl oz"),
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
    fn powered_units_keep_their_dimension_and_can_be_typed_with_ascii_keys() {
        for base in ["mm", "cm", "m", "km", "in", "ft", "yd", "mi"] {
            for (exponent, suffix) in [(2, '²'), (3, '³')] {
                let expected = format!("{base}{suffix}");
                for source in [
                    format!("{base}^{exponent}"),
                    format!("{base}{exponent}"),
                    expected.clone(),
                ] {
                    let query = format!("2^3 {source} in {expected}");
                    let QueryMode::Conversion { value, unit } = parse_query(&query) else {
                        panic!("expected conversion for {query}");
                    };
                    assert_eq!(value, 8.0, "{query}");
                    assert_eq!(unit, expected, "{query}");
                }
            }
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
            "1h30 to s",
            "1h 2min extra to s",
            "1h + 2min to s",
            "1h-2min to s",
            "--1h30min to s",
            "1min30h to s",
            "1h30hours to s",
            "1 cm³ 2 mL to mL",
            "1 mL 2 cm3 to mL",
            "1h30cm to s",
            "1h30min to g",
            "1kg 2.3.4g to g",
            "1GiB512Mb to B",
            "1C 2F to K",
            "1m² 2cm² to mm²",
            "1 km/h 2 ft/s to mph",
            "1 m/s to m",
            "1 km/h to km²",
            "1 ft2 to ft3",
            "1 ft^3 to acre",
            "1 km^2 + 1 m^2 to ha",
            "1 ms2 to m²",
            "1 m22 to m2",
            "1 m^3^2 to cm³",
            "1 gal to L",
            "1 oz to mL",
            "1 L to fl oz",
            "1 ML to mL",
            "1e308 km³ to mL",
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
