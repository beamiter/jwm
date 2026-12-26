//! WCAG 2.2 text contrast on the same opaque sRGB pair as the preview.
//! No lookup, background sampling or clipboard read is needed.
use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_char};
use crate::backend::api::ContrastAnswer;
use crate::jwm::features::clipboard::parse_color_components;

const EXAMPLE: &str = "Try #172554 on #DBEAFE";
const OPAQUE: &str = "Use an opaque background";

pub(in crate::jwm::features) fn body(query: &str) -> Option<&str> {
    let (prefix, text) = query.trim_start().split_once([':', '：'])?;
    (prefix.eq_ignore_ascii_case("contrast") || prefix == "对比度").then_some(text)
}

pub(super) fn parse(text: &str, explain: bool) -> (QueryMode, Option<CalculationDetails>) {
    match pair(text) {
        Err(reason) => (QueryMode::CalculatorHint(reason), None),
        Ok(answer) => (
            QueryMode::Contrast(answer),
            explain.then(|| answer.details()),
        ),
    }
}

// Only whitespace outside a function separates colors. Do not let an
// extra argument turn a half-edited expression into a stale copy action.
fn pair(text: &str) -> Result<ContrastAnswer, &'static str> {
    if text.chars().nth(MAX_EXPRESSION_CHARS).is_some() {
        return Err("Contrast query too long");
    }
    let text: String = text.trim().chars().map(math_char).collect();
    let split = if text.starts_with('#') {
        text.find(char::is_whitespace).ok_or(EXAMPLE)?
    } else {
        text.find(')').ok_or(EXAMPLE)? + 1
    };
    let (fg, tail) = text.split_at(split);
    let bg = tail.trim_start();
    if bg.len() == tail.len() {
        return Err(EXAMPLE);
    }
    let bg = match bg.split_once(char::is_whitespace) {
        Some((word, color)) if word.eq_ignore_ascii_case("on") => color.trim_start(),
        _ => bg,
    };
    let (fg, alpha) = parse_color_components(fg).ok_or(EXAMPLE)?;
    let (bg, background_alpha) = parse_color_components(bg).ok_or(EXAMPLE)?;
    if background_alpha != 1. {
        return Err(OPAQUE);
    }
    // Flatten once to the actual 8-bit pixels. Even transparent text is
    // a valid comparison and must yield 1:1 on its background.
    let mut foreground = [255; 4];
    let mut background = [255; 4];
    for i in 0..3 {
        background[i] = (bg[i] * 255.).round() as u8;
        let base = f64::from(background[i]);
        let text = f64::from((fg[i] * 255.).round());
        // Decimal opacity can put a channel exactly halfway between two
        // bytes. Allow for a single floating-point step over the byte range.
        let composite = (text - base).mul_add(alpha, base);
        foreground[i] = (composite + 255. * f64::EPSILON).round() as u8;
    }
    Ok(ContrastAnswer {
        foreground,
        background,
        ratio: ratio(foreground, background),
    })
}

fn ratio(a: [u8; 4], b: [u8; 4]) -> f64 {
    // Use double precision for threshold decisions, independent of
    // compositor color management and the physical monitor.
    let luminance = |rgb: [u8; 4]| {
        let linear = |channel: u8| {
            let c = f64::from(channel) / 255.;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2])
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl ContrastAnswer {
    pub(crate) fn result(self) -> String {
        // The display must not round a near miss up to a passing value.
        for limit in [3., 4.5, 7.] {
            if self.ratio < limit && self.ratio >= limit - 0.005 {
                return format!("<{limit:.2}:1");
            }
        }
        format!("{:.2}:1", self.ratio)
    }

    /// Use the same full-precision decisions for the swatches, text
    /// fallback and compact grade.
    pub(crate) fn checks(self) -> [(&'static str, f64, bool); 4] {
        [
            ("Normal AA", 4.5),
            ("Normal AAA", 7.),
            ("Large AA", 3.),
            ("Large AAA", 4.5),
        ]
        .map(|(name, limit)| (name, limit, self.ratio >= limit))
    }

    pub(crate) fn summary(self) -> &'static str {
        let [normal, enhanced, large, _] = self.checks();
        if enhanced.2 {
            "AAA text"
        } else if normal.2 {
            "AA text · AAA large"
        } else if large.2 {
            "AA large only"
        } else {
            "Below AA"
        }
    }

    fn details(self) -> CalculationDetails {
        CalculationDetails {
            heading: "WCAG 2.2",
            caption: "Text contrast".into(),
            lines: self
                .checks()
                .into_iter()
                .map(|(name, limit, pass)| {
                    let verdict = if pass { "Pass" } else { "Fail" };
                    format!("{name}   ·   {limit}:1   ·   {verdict}")
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{parse_for_panel, parse_query};

    fn answer(query: &str) -> ContrastAnswer {
        let (mode, details) = parse_for_panel(query);
        assert_eq!(parse_query(query), mode);
        assert_eq!(details.unwrap().lines.len(), 4);
        let QueryMode::Contrast(answer) = mode else {
            panic!("{query}")
        };
        answer
    }

    #[test]
    fn contrast_queries_share_color_syntax_and_keep_explicit_searches() {
        let sample = answer("contrast: #172554 on #dbeafe");
        assert_eq!(sample.result(), "12.04:1");
        assert_eq!(sample.summary(), "AAA text");
        assert_eq!(sample, answer(" CONTRAST：rgb(23, 37, 84)   ON   #DBEAFE"));
        assert_eq!(sample, answer("对比度：＃１７２５５４　＃ｄｂｅａｆｅ"));
        assert_eq!(sample.ratio, answer("contrast: #dbeafe #172554").ratio);
        assert!(matches!(
            parse_query("apps: contrast: #000 #fff"),
            QueryMode::Apps(_)
        ));
        assert!(matches!(parse_query("contrast"), QueryMode::Search(_)));
    }

    #[test]
    fn classify_normal_and_large_text_before_display_rounding() {
        for (fg, ratio, grade) in [
            ("#000", "21.00:1", "AAA text"),
            ("#767676", "4.54:1", "AA text · AAA large"),
            ("#05857f", "<4.50:1", "AA large only"),
            ("#777", "4.48:1", "AA large only"),
            ("#fff", "1.00:1", "Below AA"),
        ] {
            let value = answer(&format!("contrast: {fg} #fff"));
            assert_eq!(value.result(), ratio);
            assert_eq!(value.summary(), grade);
        }
        let details = answer("contrast: #05857f #fff").details();
        assert!(details.lines[0].ends_with("Fail"));
        assert!(details.lines[2].ends_with("Pass"));
    }

    #[test]
    fn half_byte_rounding_keeps_normal_and_large_aa_on_the_correct_side() {
        let normal = answer("contrast: rgba(249,249,249,0.7) #545454");
        assert_eq!(normal, answer("contrast: #c8c8c8 #545454"));
        assert!(normal.checks()[0].2);
        let large = answer("contrast: rgba(165,165,165,0.53) #0f0f0f");
        assert_eq!(large, answer("contrast: #5f5f5f #0f0f0f"));
        assert!(large.checks()[2].2);
    }

    #[test]
    fn alpha_composites_before_measuring_and_background_must_be_opaque() {
        let sample = answer("contrast: rgba(0,0,0,0.5) hsl(0, 0%, 100%)");
        assert_eq!(sample.foreground, [128, 128, 128, 255]);
        assert_eq!(sample, answer("contrast: #808080 #fff"));
        assert_eq!(answer("contrast: #fff0 #000").result(), "1.00:1");
        for text in [
            "contrast:",
            "contrast: #123",
            "contrast: #abc #fff0",
            "contrast: #abc on #fff extra",
            "contrast: #abc #fff #000",
            "contrast: rgb(1,2,3)#000",
            "contrast: rgba(1,2,3,NaN) #fff",
            "contrast: red on blue",
            "对比度：#FFF ＃ＺＺＺ",
            &format!("contrast: #000 {}#fff", " ".repeat(MAX_EXPRESSION_CHARS)),
        ] {
            assert!(
                matches!(parse_for_panel(text), (QueryMode::CalculatorHint(_), None)),
                "{text}"
            );
        }
    }
}
