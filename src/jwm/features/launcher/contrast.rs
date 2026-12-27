//! WCAG 2.2 text contrast on the same opaque sRGB pair as the preview.
//! No lookup, background sampling or clipboard read is needed.
use super::{CalculationDetails, MAX_EXPRESSION_CHARS, QueryMode, math_char};
use crate::backend::api::ContrastAnswer;
use crate::jwm::features::clipboard::parse_color_components;

const EXAMPLE: &str = "Try #172554 on #DBEAFE";
const OPAQUE: &str = "Use an opaque background";
const TARGET: &str = "Try to AA, AAA, AA large or AAA large";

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
    let text: String = text
        .trim()
        .chars()
        .map(math_char)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let (text, goal) = match text
        .rsplit_once(" to ")
        .or_else(|| text.rsplit_once("调至"))
    {
        Some((pair, goal)) => {
            let limit = match goal.trim() {
                "aa large" | "大字aa" => 3.,
                "aa" | "aaa large" | "大字aaa" => 4.5,
                "aaa" => 7.,
                _ => return Err(TARGET),
            };
            (pair.trim_end(), Some(limit))
        }
        None => (text.as_str(), None),
    };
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
    let measured = ContrastAnswer {
        foreground,
        background,
        ratio: ratio(foreground, background),
        suggested_from: None,
    };
    match goal {
        None => Ok(measured),
        Some(limit) => suggest(measured, limit).ok_or("No passing text color · change background"),
    }
}

// Search both straight sRGB ramps, holding the background fixed. Starting
// from a failing pair, each monotone luminance ramp can leave the failing
// interval only once. Test the rounded pixels that will actually be copied.
fn suggest(measured: ContrastAnswer, limit: f64) -> Option<ContrastAnswer> {
    let original = measured.foreground;
    let answer = ContrastAnswer {
        suggested_from: Some(original),
        ..measured
    };
    if answer.ratio >= limit {
        return Some(answer);
    }
    let first_passing = |end: u32| {
        let sample = |step: u32| {
            let mut foreground = original;
            for channel in &mut foreground[..3] {
                let mixed = u32::from(*channel) * (255 - step) + end * step;
                *channel = ((mixed + 127) / 255) as u8;
            }
            ContrastAnswer {
                foreground,
                ratio: ratio(foreground, answer.background),
                ..answer
            }
        };
        let (mut lo, mut hi) = (0, 255);
        let mut best = sample(hi);
        if best.ratio < limit {
            return None;
        }
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            let candidate = sample(mid);
            if candidate.ratio >= limit {
                hi = mid;
                best = candidate;
            } else {
                lo = mid;
            }
        }
        Some(best)
    };
    [0, 255]
        .into_iter()
        .filter_map(first_passing)
        .min_by_key(|sample| {
            original
                .iter()
                .zip(sample.foreground)
                .map(|(&a, b)| u32::from(a.abs_diff(b)).pow(2))
                .sum::<u32>()
        })
}

fn ratio(a: [u8; 4], b: [u8; 4]) -> f64 {
    // Search candidates and the background share the same 256 possible
    // channel values. Linearize each once, keeping f64 for WCAG cutoffs.
    static LINEAR: std::sync::LazyLock<[f64; 256]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|byte| {
            let c = byte as f64 / 255.;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    let table = &*LINEAR;
    let luminance = |[r, g, b, _]: [u8; 4]| {
        0.2126 * table[r as usize] + 0.7152 * table[g as usize] + 0.0722 * table[b as usize]
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl ContrastAnswer {
    pub(crate) fn copy_text(self) -> String {
        if self.suggested_from.is_some() {
            let [r, g, b, _] = self.foreground;
            format!("#{r:02X}{g:02X}{b:02X}")
        } else {
            self.result()
        }
    }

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
            caption: match self.suggested_from {
                Some(original) if original == self.foreground => {
                    format!("Already passes · {}", self.result())
                }
                Some(original) => {
                    let before = Self {
                        ratio: ratio(original, self.background),
                        ..self
                    };
                    format!("{} → {}", before.result(), self.result())
                }
                None => "Text contrast".into(),
            },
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
    fn suggestions_return_a_passing_opaque_pixel_and_keep_the_original_pair() {
        for (query, hex, limit) in [
            ("contrast: #777 on #fff to AA", "#767676", 4.5),
            ("contrast: #777 on #fff to AAA", "#595959", 7.),
            ("contrast: #000 #000 TO aa", "#757575", 4.5),
            ("contrast: #777 #fff to AA large", "#777777", 3.),
            ("contrast: #777 #fff to AAA large", "#767676", 4.5),
            ("contrast: #0000 rgb(0,0,0) to aa", "#757575", 4.5),
            ("contrast: #777 hsl(0, 0%, 100%) to aaa", "#595959", 7.),
            ("对比度：＃７７７ ＃ｆｆｆ调至ＡＡＡ", "#595959", 7.),
            ("对比度：＃７７７ ＃ｆｆｆ 调至 大字ＡＡ", "#777777", 3.),
            ("contrast: #123456 #fff to AA", "#123456", 4.5),
        ] {
            let sample = answer(query);
            assert_eq!(sample.copy_text(), hex, "{query}");
            assert!(sample.ratio >= limit);
            assert_eq!(sample.foreground[3], 255);
        }
        let sample = answer("contrast: #777 on #fff to AA");
        assert_eq!(sample.suggested_from, Some([119, 119, 119, 255]));
        assert_eq!(sample.background, [255; 4]);
        assert_eq!(sample.details().caption, "4.48:1 → 4.54:1");
        assert_eq!(answer("contrast: #777 #fff").copy_text(), "4.48:1");
        let near = answer("contrast: #05857f #fff to AA");
        assert!(near.ratio >= 4.5);
        assert_ne!(near.copy_text(), "#05857F");
    }

    #[test]
    fn unavailable_or_partial_contrast_targets_do_not_copy_a_ratio() {
        for query in [
            "contrast: #777 on #777 to AAA",
            "contrast: #777 #fff to",
            "contrast: #777 #fff to A",
            "contrast: #777 #fff to AAAA",
            "contrast: #777 #fff to AA l",
            "contrast: #000 #fff to AA to AAA",
            "contrast: #fff #0008 to AA",
            "对比度：＃１２３ ＃ｆｆｆ调至",
        ] {
            assert!(
                matches!(parse_for_panel(query), (QueryMode::CalculatorHint(_), None)),
                "{query}"
            );
        }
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
