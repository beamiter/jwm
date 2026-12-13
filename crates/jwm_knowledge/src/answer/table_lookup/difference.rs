//! Exact decimal calculations over independently verified table values.

use super::super::decimal::{parse, render};
use super::super::{TableCalculationUnit, TableOperation};
use super::{mark, matches};
use std::ops::Range;

pub(super) struct Request {
    pub operation: TableOperation,
    marker: Range<usize>,
    order_at: Option<usize>,
    reverse_order: bool,
    points: bool,
    positive: bool,
}

impl Request {
    pub fn parse(text: &str, words: &[String]) -> Option<Self> {
        // A bare percent request can mean either relative change or a
        // subtraction of percentages. Require the explicit points unit.
        if text.replace("(%)", "").contains('%') || words.iter().any(|word| word == "relative") {
            return None;
        }
        let points = words
            .windows(2)
            .any(|pair| pair[0] == "percentage" && matches!(pair[1].as_str(), "point" | "points"))
            || !matches(words, &["百".into(), "分".into(), "点".into()]).is_empty();
        let markers: Vec<_> = words
            .iter()
            .enumerate()
            .filter(|(_, word)| {
                matches!(word.as_str(), "minus" | "difference" | "subtract")
                    || (points && matches!(word.as_str(), "higher" | "exceed"))
            })
            .map(|(index, word)| (index..index + 1, word.as_str()))
            .chain(
                matches(words, &["减".into(), "去".into()])
                    .into_iter()
                    .map(|span| (span, "minus")),
            )
            .chain(
                matches(words, &["差".into(), "值".into()])
                    .into_iter()
                    .map(|span| (span, "difference")),
            )
            .chain(
                matches(words, &["相".into(), "差".into()])
                    .into_iter()
                    .map(|span| (span, "difference")),
            )
            .collect();
        let [(marker, kind)] = markers.as_slice() else {
            return None;
        };
        let order_at = match *kind {
            "subtract" | "higher" => {
                let word = if *kind == "subtract" { "from" } else { "than" };
                let mut separators = (marker.end..words.len()).filter(|&i| words[i] == word);
                let separator = separators.next()?;
                if separators.next().is_some() {
                    return None;
                }
                Some(separator)
            }
            "minus" | "exceed" => Some(marker.start),
            _ => None,
        };
        Some(Self {
            operation: if order_at.is_some() {
                TableOperation::Subtract
            } else {
                TableOperation::Difference
            },
            marker: marker.clone(),
            order_at,
            reverse_order: *kind == "subtract",
            points,
            positive: matches!(*kind, "higher" | "exceed"),
        })
    }

    pub fn cover(&self, words: &[String], covered: &mut [bool]) {
        for phrase in [
            &["difference"][..],
            &["minus"],
            &["subtract"],
            &["between"],
            &["how", "much"],
            &["on", "the", "printed", "score", "scale"],
            &["减", "去"],
            &["差", "值"],
            &["相", "差"],
            &["与"],
        ] {
            mark(
                covered,
                &matches(
                    words,
                    &phrase
                        .iter()
                        .map(|token| (*token).into())
                        .collect::<Vec<_>>(),
                ),
            );
        }
        if self.operation == TableOperation::Difference {
            mark(covered, &matches(words, &["absolute".into()]));
        }
        if self.positive {
            covered[self.marker.clone()].fill(true);
            mark(covered, &matches(words, &["how".into(), "many".into()]));
            mark(covered, &matches(words, &["than".into()]));
        }
        if self.points {
            for phrase in [
                &["percentage", "point"][..],
                &["percentage", "points"],
                &["百", "分", "点"],
            ] {
                mark(
                    covered,
                    &matches(
                        words,
                        &phrase
                            .iter()
                            .map(|token| (*token).into())
                            .collect::<Vec<_>>(),
                    ),
                );
            }
        }
    }

    pub fn is_header_label(&self, words: &[String], hits: &[Range<usize>]) -> bool {
        hits.iter().any(|hit| {
            hit.start <= self.marker.start
                && self.marker.end <= hit.end
                && (hit != &self.marker
                    || self.operation == TableOperation::Difference
                        && words[..hit.start]
                            .last()
                            .is_some_and(|word| word == "printed"))
        })
    }

    /// Bind each operand on the appropriate side of the spoken operator.
    pub fn order(&self, a: &[Range<usize>], b: &[Range<usize>]) -> Option<bool> {
        let Some(operator) = self.order_at else {
            return Some(a.first()?.start > b.first()?.start);
        };
        let before = |spans: &[Range<usize>]| spans.iter().all(|span| span.end <= operator);
        let after = |spans: &[Range<usize>]| spans.iter().all(|span| span.start > operator);
        match (before(a) && after(b), before(b) && after(a)) {
            (true, false) => Some(self.reverse_order),
            (false, true) => Some(!self.reverse_order),
            _ => None,
        }
    }

    pub fn compute(
        &self,
        left: &str,
        right: &str,
    ) -> Option<(String, Option<TableCalculationUnit>)> {
        let left = parse(left)?;
        let right = parse(right)?;
        if self.points && !left.is_percent() {
            return None;
        }
        let (mut result, scale) = left.checked_sub(&right)?;
        if self.positive && result <= 0 {
            return None;
        }
        if self.operation == TableOperation::Difference {
            result = result.checked_abs()?;
        }
        Some((
            render(result, scale),
            left.is_percent()
                .then_some(TableCalculationUnit::PercentagePoints),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answer::decimal::parse_for_ordering;
    use std::cmp::Ordering;

    fn request(operation: TableOperation, points: bool) -> Request {
        Request {
            operation,
            marker: 0..0,
            order_at: None,
            reverse_order: false,
            points,
            positive: false,
        }
    }

    #[test]
    fn subtraction_is_decimal_and_preserves_order_without_relabeling_scale() {
        let signed = request(TableOperation::Subtract, false);
        assert_eq!(signed.compute("0.31", "0.26").unwrap().0, "0.05");
        assert_eq!(signed.compute("0.26", "0.31").unwrap().0, "-0.05");
        assert_eq!(
            signed
                .compute("9007199254740993", "9007199254740992")
                .unwrap()
                .0,
            "1"
        );
        assert_eq!(signed.compute("−0.020", "+.01").unwrap().0, "-0.03");
        let absolute = request(TableOperation::Difference, false);
        assert_eq!(absolute.compute("2", "3.20").unwrap().0, "1.2");
    }

    #[test]
    fn points_require_a_shared_percent_scale_and_invalid_cells_are_declined() {
        let points = request(TableOperation::Difference, true);
        assert_eq!(
            points.compute("68%", "64%"),
            Some(("4".into(), Some(TableCalculationUnit::PercentagePoints)))
        );
        assert_eq!(points.compute("0.68", "0.64"), None);
        assert_eq!(points.compute("68%", "0.64"), None);
        let raw = request(TableOperation::Subtract, false);
        for bad in [
            "N/A",
            "1,200",
            "12k",
            "1.2±0.1",
            "0.26*",
            "3.",
            "1e-2",
            "1.1234567891234",
        ] {
            assert!(raw.compute(bad, "0.26").is_none(), "{bad}");
        }
    }

    #[test]
    fn exact_order_handles_ties_and_values_too_large_to_align() {
        let compare = |left, right| parse(left).unwrap().compare(&parse(right).unwrap());
        assert_eq!(compare("-0.00", "+0"), Some(Ordering::Equal));
        assert_eq!(compare("90.0%", "90.000%"), Some(Ordering::Equal));
        assert_eq!(compare("-10", "−2.5"), Some(Ordering::Less));
        assert_eq!(compare("2%", "2"), None);
        let large = "9999999999999999999999999999";
        assert_eq!(compare(large, "1.000000000001"), Some(Ordering::Greater));
        assert_eq!(
            compare("-1.000000000001", &format!("-{large}")),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn ordering_retains_precision_beyond_the_calculation_scale() {
        let left = "1.00000000000000001";
        let right = "1.00000000000000002";
        assert!(parse(left).is_none());
        assert_eq!(
            parse_for_ordering(left)
                .unwrap()
                .compare(&parse_for_ordering(right).unwrap()),
            Some(Ordering::Less)
        );
        assert_eq!(
            parse_for_ordering("1.2000000000000000000000")
                .unwrap()
                .compare(&parse("1.2").unwrap()),
            Some(Ordering::Equal)
        );
    }
}
