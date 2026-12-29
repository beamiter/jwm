//! Local, bounded unit conversions for the launcher. Reuse the arithmetic
//! parser for the quantity and require a complete, compatible pair of units.

mod transfer;

use super::{
    CALCULATOR_EXAMPLE, CalculationDetails, QueryMode, Token, evaluate_tokens, expression_hint,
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
    DataRate,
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
        "C" | "c" | "°C" | "°c" | "℃" | "摄氏度" => (Temperature, "°C", 1.0),
        "F" | "f" | "°F" | "°f" | "℉" | "华氏度" => (Temperature, "°F", 1.8),
        "K" | "开尔文" => (Temperature, "K", 1.0),
        _ => match spatial_unit(name) {
            Some(unit) => unit,
            None => return transfer::data_unit(name),
        },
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

const UNITS: &str = "Use compatible units, e.g. 5 km to mi";

pub(super) fn convert(
    normalized: &str,
    unit_start: usize,
    tokens: &[Token],
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    let (source, destination) = [" to ", "→", "->", "转", " in "]
        .iter()
        .find_map(|separator| normalized.rsplit_once(*separator))
        .ok_or(CALCULATOR_EXAMPLE)?;
    let to = unit(destination.trim()).ok_or(UNITS)?;
    if let Some(query) = transfer::RateQuery::parse(source, to.dimension) {
        return query.solve(unit_start, tokens, to, explain);
    }
    if let Some(at) = operator(source, unit_start) {
        return combine(source, unit_start, tokens, at, &to, explain);
    }
    let (input, from) = quantity(source, unit_start, tokens, to.dimension)?;
    let value = convert_value(input, &from, &to)?;
    let mode = QueryMode::Conversion {
        value,
        unit: to.symbol,
    };
    Ok((mode, explain.then(|| equivalents(input, &from, &to))))
}

// The arithmetic tokenizer has already consumed the numeric prefix, including
// exponent signs and operators inside functions. Only split after a unit.
fn operator(text: &str, start: usize) -> Option<usize> {
    text.get(start..)?.find(['+', '-']).map(|at| start + at)
}

// Use a common integral multiple of every unit in the dimension. This keeps
// 1 ft − 12 in and 1 h − 60 min at zero regardless of the output unit.
// Area includes thirds (亩), volume includes 1/128 of a US gallon.
fn increments(unit: &Unit) -> f64 {
    use Dimension::*;
    let factor = match unit.dimension {
        Length => 1e7,
        Area => 3e8,
        Volume => 16e12,
        Speed => 36e6,
        Mass => 1e9,
        Time => 1e3,
        Storage | DataRate => 8.0,
        Temperature => unreachable!("absolute temperatures are not additive"),
    };
    (unit.scale * factor).round()
}

fn combine(
    source: &str,
    start: usize,
    tokens: &[Token],
    at: usize,
    to: &Unit,
    explain: bool,
) -> Result<(QueryMode, Option<CalculationDetails>), &'static str> {
    if to.dimension == Dimension::Temperature {
        return Err("Convert one absolute temperature at a time");
    }
    let (first, mut rest) = source.split_at(at);
    let mut parts = smallvec::SmallVec::<[(f64, f64); 8]>::new();
    let mut ends = smallvec::SmallVec::<[usize; 4]>::new();
    let mut push = |sign: f64, text: &str, start, tokens: &[Token]| {
        visit_quantity(text, start, tokens, to.dimension, |input, part, _| {
            parts.push((sign * input, increments(part)));
            Ok(())
        })?;
        ends.push(parts.len());
        Ok::<_, &'static str>(())
    };
    push(1.0, first, start, tokens)?;
    while !rest.is_empty() {
        let sign = if rest.starts_with('-') { -1.0 } else { 1.0 };
        let next = rest[1..].trim_start();
        if next.starts_with(['+', '-']) {
            return Err(UNITS);
        }
        let (tokens, start) = super::tokenize(next).ok_or(UNITS)?;
        // Do not silently interpret "1 h - 2 + 3 min" as subtracting
        // five minutes. Require parentheses around a nested sum.
        let mut depth = 0;
        for token in &tokens {
            match token {
                Token::Open | Token::Call(_) => depth += 1,
                Token::Close => depth -= 1,
                Token::Plus | Token::Minus if depth == 0 => return Err(UNITS),
                _ => {}
            }
        }
        let (term, tail) = next.split_at(operator(next, start).unwrap_or(next.len()));
        push(sign, term, start, &tokens)?;
        rest = tail;
    }
    // The largest factor is below 2^76. Leave room for up to 256
    // components. Only rescale huge inputs so subnormals usually pass
    // through an integral scale without an intermediate rounding.
    let divisor = if parts
        .iter()
        .any(|(x, _)| x.abs() > f64::MAX / 2.0_f64.powi(84))
    {
        2.0_f64.powi(84)
    } else {
        1.0
    };
    let scale = increments(to) / divisor;
    let mut amounts = smallvec::SmallVec::<[f64; 8]>::new();
    amounts.resize(parts.len(), 0.0);
    for (i, (input, ticks)) in parts.into_iter().enumerate() {
        // Snap decimal amounts such as 0.07 m to a whole increment only
        // when the reverse conversion gives exactly the original input.
        let nearest = (input * ticks).round();
        let amount = if nearest / ticks == input {
            nearest / divisor
        } else {
            input * (ticks / divisor)
        };
        if !amount.is_finite() || (amount == 0.0 && input != 0.0) {
            return Err("Result out of range");
        }
        amounts[i] = amount;
        // At 2^53 the product can lose whole increments. Keep its low
        // bits for the total without changing the preview boundaries.
        if amount.abs() >= 2.0_f64.powi(53) {
            amounts.push(input.mul_add(ticks / divisor, -amount));
        }
    }
    // Sum every component together, so a small part survives cancellation
    // of two much larger terms. Group only the displayed breakdown.
    let converted = |values: &[f64]| {
        let sum = super::total(values, false);
        let value = sum / scale;
        if !value.is_finite() || (sum != 0.0 && value == 0.0) {
            return Err("Result out of range");
        }
        Ok(value)
    };
    let value = converted(&amounts)?;
    // A displayed term can overflow even when the final answer is zero.
    let mut terms = smallvec::SmallVec::<[f64; 4]>::new();
    let mut begin = 0;
    for end in ends {
        terms.push(converted(&amounts[begin..end])?);
        begin = end;
    }
    let details = explain.then(|| {
        let n = terms.len();
        let line = |i: usize| {
            let amount = terms[i];
            let prefix = if amount < 0.0 {
                "− "
            } else if i == 0 {
                ""
            } else {
                "+ "
            };
            format!(
                "{prefix}{} {}",
                super::format_conversion(amount.abs()),
                to.symbol
            )
        };
        let lines = if n > 4 {
            vec![
                line(0),
                line(1),
                format!("…  {} more terms", n - 3),
                line(n - 1),
            ]
        } else {
            (0..n).map(line).collect()
        };
        CalculationDetails {
            heading: "Unit arithmetic",
            caption: format!("{n} terms in {}", to.symbol),
            lines,
        }
    });
    Ok((
        QueryMode::Conversion {
            value,
            unit: to.symbol,
        },
        details,
    ))
}

// A complete unit always wins, including m2, ft3 and US fl oz. Only
// try multiple components when the entire suffix isn't a single unit.
fn quantity(
    text: &str,
    unit_start: usize,
    tokens: &[Token],
    dimension: Dimension,
) -> Result<(f64, Unit), &'static str> {
    let mut total = 0.0;
    let first = visit_quantity(text, unit_start, tokens, dimension, |value, part, first| {
        if part.scale == first.scale {
            total = value;
        } else {
            total += convert_value(value, part, first)?;
        }
        Ok(())
    })?;
    Ok((total, first))
}

// Conversions and rates use the largest unit. Sums instead scale each
// component directly so that e.g. 1h1min − 61min cancels exactly.
fn visit_quantity(
    text: &str,
    unit_start: usize,
    tokens: &[Token],
    dimension: Dimension,
    mut visit: impl FnMut(f64, &Unit, &Unit) -> Result<(), &'static str>,
) -> Result<Unit, &'static str> {
    let name = text.get(unit_start..).ok_or(CALCULATOR_EXAMPLE)?;
    if let Some(from) = unit(name.trim()) {
        if from.dimension != dimension {
            return Err(UNITS);
        }
        let value = evaluate_tokens(tokens, false, None).ok_or_else(|| expression_hint(tokens))?;
        visit(value, &from, &from)?;
        return Ok(from);
    }

    // A leading sign applies to the whole descending series of decimal
    // quantities. Each explicit addition or subtraction starts a new one.
    use Dimension::*;
    if !matches!(dimension, Length | Mass | Time | Volume | Storage) {
        return Err(UNITS);
    }
    let text = text.trim();
    let sign = if text.starts_with('-') { -1.0 } else { 1.0 };
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text).trim_start();
    let (value, first, mut rest) = component(unsigned, dimension).ok_or(UNITS)?;
    if rest.is_empty() {
        return Err(UNITS);
    }
    visit(sign * value, &first, &first)?;
    let mut previous_scale = first.scale;
    while !rest.is_empty() {
        let (value, part, tail) = component(rest, dimension).ok_or(UNITS)?;
        // Cubing a length can round an equal unit size up by one ULP
        // (cm³ versus mL). Neither spelling may repeat the same size.
        if previous_scale - part.scale <= previous_scale * f64::EPSILON {
            return Err(UNITS);
        }
        visit(sign * value, &part, &first)?;
        previous_scale = part.scale;
        rest = tail;
    }
    Ok(first)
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

fn equivalents(input: f64, from: &Unit, to: &Unit) -> CalculationDetails {
    let mut lines = vec![format!(
        "{} {}",
        super::format_conversion(input),
        from.symbol
    )];
    let heading = append_equivalents(&mut lines, from.symbol, to, |other| {
        convert_value(input, from, other)
    });
    CalculationDetails {
        heading,
        caption: "Equivalent values".into(),
        lines,
    }
}

fn append_equivalents(
    lines: &mut Vec<String>,
    skip: &str,
    to: &Unit,
    value_for: impl Fn(&Unit) -> Result<f64, &'static str>,
) -> &'static str {
    let (heading, alternatives): (_, &[&str]) = match to.dimension {
        Dimension::Length => ("Length", &["m", "km", "ft", "mi"]),
        Dimension::Area => ("Area", &["m²", "km²", "ft²"]),
        Dimension::Volume => ("Volume", &["L", "m³", "ml"]),
        Dimension::Speed => ("Speed", &["m/s", "km/h", "mph"]),
        Dimension::Mass => ("Mass", &["kg", "g", "lb"]),
        Dimension::Time => ("Time", &["s", "min", "h"]),
        Dimension::Storage => ("Storage", &["B", "MB", "MiB", "GiB"]),
        Dimension::DataRate => ("Data rate", &["Mbps", "MB/s", "MiB/s", "Gbps"]),
        Dimension::Temperature => ("Temperature", &["C", "F", "K"]),
    };
    for name in alternatives {
        let Some(other) = unit(name) else { continue };
        if other.symbol == to.symbol || other.symbol == skip {
            continue;
        }
        if let Ok(value) = value_for(&other) {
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
    heading
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{MAX_EXPRESSION_CHARS, format_conversion, parse_query};

    #[test]
    fn conversions_share_arithmetic_and_accept_ime_input() {
        for (query, number, symbol) in [
            ("1 mi to km", "1.609344", "km"),
            ("sqrt(81) m to cm", "900", "cm"),
            ("＝绝对值（−１２）英寸转厘米", "30.48", "cm"),
            ("(2 + cbrt(-1)) ft3 to L", "28.316846592", "L"),
            ("2*pi m to cm", "628.31853071796", "cm"),
            ("π米转厘米", "314.15926535898", "cm"),
            ("sqrt(0.25)h in min", "30", "min"),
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
    fn add_and_subtract_compatible_quantities_before_copying() {
        use crate::jwm::features::launcher::parse_for_panel;
        for (query, expected, symbol) in [
            ("1 m + 1 m to cm", "200", "cm"),
            ("1h + 2min to s", "3720", "s"),
            ("1h-2min to s", "3480", "s"),
            ("1 km^2 + 1 m^2 to ha", "100.0001", "ha"),
            ("1h30min + 45min to min", "135", "min"),
            ("-1h30min + 20min - 1min30s → s", "-4290", "s"),
            ("＝２公里－３５０米转米", "1650", "m"),
            ("１小时３０分＋４５分钟转分钟", "135", "min"),
            ("1 GiB - 256 MiB to MiB", "768", "MiB"),
            ("8 Mbps + 1 MB/s to Mbps", "16", "Mbps"),
            ("1 GB - 8 Gbit -> B", "0", "B"),
            ("36 km/h - 1 m/s in km/h", "32.4", "km/h"),
            ("(2+3)*2 kg - (1+2) g to g", "9997", "g"),
            ("15% of 2 h + avg(2,4) min to min", "21", "min"),
            ("1s + 1e-3s - 1e+2ms to ms", "901", "ms"),
            ("1 ft - 12 in to mi", "0", "mi"),
            ("5 ft 10 in + 2 in in ft", "6", "ft"),
            ("1h1min - 61min to h", "0", "h"),
            ("0.07 m - 7 cm to mm", "0", "mm"),
            ("1.1 ft - 13.2 in to in", "0", "in"),
            ("10000000000000000m 1cm - 1e16m to cm", "1", "cm"),
            ("1000000000000000m-999999999999999m to m", "1", "m"),
            ("1e-323 m - 5e-324 m to m", "4.9406564584125e-324", "m"),
            ("1 m + 1e-19 m - 1 m to m", "1e-19", "m"),
            ("1 US gal - 128 US fl oz to L", "0", "L"),
            ("1L250mL - 500cm³ to mL", "750", "mL"),
            ("1e16 m + 1 m - 1e16 m to m", "1", "m"),
            ("1e308 h + 1 h to h", "1e308", "h"),
        ] {
            let (mode, details) = parse_for_panel(query);
            assert_eq!(mode, parse_query(query));
            let QueryMode::Conversion { value, unit } = mode else {
                panic!("expected conversion for {query}, got {mode:?}");
            };
            assert_eq!(
                (format_conversion(value).as_str(), unit),
                (expected, symbol),
                "{query}"
            );
            assert_eq!(details.unwrap().heading, "Unit arithmetic");
        }
        let overflow = "=9e307 kg - 9e307 kg to lb";
        let hint = QueryMode::CalculatorHint("Result out of range");
        assert_eq!(parse_query(overflow), hint);
        assert_eq!(parse_for_panel(overflow), (hint, None));

        let (_, details) = parse_for_panel("1h - 30min + 90s to min");
        let details = details.unwrap();
        assert_eq!(details.caption, "3 terms in min");
        assert_eq!(details.lines, ["60 min", "− 30 min", "+ 1.5 min"]);
        let (_, details) = parse_for_panel("1h+1h+1h+1h+2h-3h to h");
        assert_eq!(
            details.unwrap().lines,
            ["1 h", "+ 1 h", "…  3 more terms", "− 3 h"]
        );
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
            "1h30 to s",
            "1h + 1 m to min",
            "1h + 2 to min",
            "1h + min to s",
            "1h - 2 + 3min to s",
            "1h +- 1min to s",
            "1h - -1min to s",
            "1h + to s",
            "1h + 15min - to s",
            "1h + 1/0 min to s",
            "1h + 1min30h to s",
            "1h + 1min extra to s",
            "1 C + 2 F to K",
            "1 K - 1 K to K",
            "1 MB - 1 Mb to B",
            "1 m + 2 m at 1 m/s to s",
            "1e308 h + 1e308 h to h",
            "1e-320 B + 1e-320 B to TiB",
            "1h 2min extra to s",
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
