//! Veto unresolved answers to requests for two named measurements.

struct MeasurePair {
    names: [String; 2],
    metric: Vec<String>,
}

impl MeasurePair {
    fn parse(question: &str) -> Option<Self> {
        let words = words(question);
        let (verb, mut rest) = words.split_first()?;
        if !matches!(verb.as_str(), "report" | "give") {
            return None;
        }
        if matches!(rest.first()?.as_str(), "the" | "both") {
            rest = &rest[1..];
        }
        let [first, connector, second, rest @ ..] = rest else {
            return None;
        };
        if connector != "and"
            || first == second
            || ![first, second]
                .iter()
                .all(|name| !name.is_empty() && name.bytes().all(|ch| ch.is_ascii_alphabetic()))
            || words
                .iter()
                .any(|word| matches!(word.as_str(), "revisions" | "releases" | "respectively"))
        {
            return None;
        }
        let end = rest
            .iter()
            .position(|word| {
                matches!(
                    word.as_str(),
                    "for" | "in" | "under" | "with" | "at" | "on" | "retaining"
                )
            })
            .unwrap_or(rest.len());
        let metric = &rest[..end];
        if !(1..=5).contains(&metric.len())
            || metric
                .iter()
                .any(|word| !word.bytes().all(|ch| ch.is_ascii_alphabetic()) || word == "and")
            || !matches!(
                measurement_name(metric.last()?),
                "latency"
                    | "delay"
                    | "duration"
                    | "time"
                    | "rate"
                    | "score"
                    | "accuracy"
                    | "precision"
                    | "recall"
                    | "throughput"
            )
        {
            return None;
        }
        Some(Self {
            names: [first.clone(), second.clone()],
            metric: metric.to_vec(),
        })
    }
}

struct Observation {
    value: String,
    unit: &'static str,
    statement: Vec<String>,
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.trim_matches(['.', ',', ';', ':', '?'])
                .to_ascii_lowercase()
        })
        .collect()
}

fn measurement_name(word: &str) -> &str {
    match word {
        "latencies" => "latency",
        "accuracies" => "accuracy",
        _ => word.strip_suffix('s').unwrap_or(word),
    }
}

fn decimal(text: &str) -> Option<String> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || !whole.bytes().all(|ch| ch.is_ascii_digit())
        || !fraction.bytes().all(|ch| ch.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        Some(whole.to_owned())
    } else {
        Some(format!("{whole}.{fraction}"))
    }
}

fn unit(word: &str) -> Option<&'static str> {
    match word {
        "milliseconds" | "ms" => Some("ms"),
        "seconds" | "s" => Some("s"),
        "microseconds" | "us" | "µs" | "μs" => Some("µs"),
        "nanoseconds" | "ns" => Some("ns"),
        "percent" | "%" => Some("%"),
        _ => None,
    }
}

fn sentences(text: &str) -> impl Iterator<Item = &str> {
    let mut end = 0;
    text.char_indices().filter_map(move |(at, ch)| {
        if !matches!(ch, '.' | '!' | '?')
            || !text[at + ch.len_utf8()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        {
            return None;
        }
        let start = end;
        end = at + ch.len_utf8();
        Some(&text[start..end])
    })
}

/// Veto an explicitly paired measurement answer with a directly unavailable
/// side or incompatible values in the same literal measurement statement.
pub(crate) fn unresolved_measurement_pair<'a>(
    question: &str,
    quotes: impl IntoIterator<Item = &'a str>,
) -> bool {
    let Some(pair) = MeasurePair::parse(question) else {
        return false;
    };
    let mut observed: [Vec<Observation>; 2] = [Vec::new(), Vec::new()];
    let mut unavailable = [false; 2];

    for quote in quotes {
        for sentence in sentences(quote) {
            let words = words(sentence);
            let positions = pair
                .names
                .each_ref()
                .map(|name| words.iter().position(|word| word == name));
            let (side, at) = match positions {
                [Some(at), None] => (0, at),
                [None, Some(at)] => (1, at),
                // A joint observation can explicitly report both values.
                [Some(_), Some(_)] => return false,
                [None, None] => continue,
            };
            let mut rest = &words[at + 1..];
            if rest.first().is_some_and(|word| word == "model") {
                rest = &rest[1..];
            }
            let metric_start = if rest.first().is_some_and(|word| word == "has") {
                1
            } else {
                0
            };

            if let Some(verb) = rest.iter().position(|word| word == "was" || word == "is")
                && verb > 0
                && rest[verb + 1..].len() == 2
                && rest[verb + 1] == "not"
                && matches!(
                    rest[verb + 2].as_str(),
                    "recorded" | "measured" | "reported"
                )
                && rest[..verb].iter().all(|word| {
                    pair.metric
                        .iter()
                        .any(|metric| measurement_name(metric) == measurement_name(word))
                })
                && measurement_name(&rest[verb - 1])
                    == measurement_name(pair.metric.last().unwrap())
            {
                unavailable[side] = true;
                continue;
            }
            if words.iter().any(|word| {
                matches!(
                    word.as_str(),
                    "not"
                        | "never"
                        | "may"
                        | "might"
                        | "approximately"
                        | "about"
                        | "estimated"
                        | "between"
                        | "versus"
                        | "ratio"
                        | "respectively"
                        | "up"
                        | "under"
                        | "over"
                )
            }) {
                continue;
            }

            let metric_end = metric_start + pair.metric.len();
            let Some(actual_metric) = rest.get(metric_start..metric_end) else {
                continue;
            };
            if !actual_metric
                .iter()
                .zip(&pair.metric)
                .all(|(actual, expected)| measurement_name(actual) == measurement_name(expected))
            {
                continue;
            }
            let [verb, amount, label] = &rest[metric_end..] else {
                continue;
            };
            if !matches!(verb.as_str(), "is" | "was" | "of") {
                continue;
            }
            let (Some(value), Some(unit)) = (decimal(amount), unit(label)) else {
                continue;
            };
            let mut statement = words.clone();
            statement[at + 1 + metric_end + 1] = "#".to_owned();
            statement[at + 1 + metric_end + 2] = unit.to_owned();
            observed[side].push(Observation {
                value,
                unit,
                statement,
            });
        }
    }
    if (0..2).any(|side| {
        unavailable[side] && observed[side].is_empty() && !observed[1 - side].is_empty()
    }) {
        return true;
    }
    observed.iter().any(|side| {
        side.iter().enumerate().any(|(at, first)| {
            side[at + 1..].iter().any(|second| {
                first.unit == second.unit
                    && first.statement == second.statement
                    && first.value != second.value
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = "Report the Iris and Hazel median query latencies for Aurora.";

    #[test]
    fn detects_an_explicitly_unavailable_side_and_inconsistent_values() {
        let iris = "With warm cache, Iris median query latency is 16 milliseconds.";
        let hazel = "With warm cache, Hazel median query latency is 9 milliseconds.";
        assert!(unresolved_measurement_pair(
            REQUEST,
            [iris, "Hazel median latency was not recorded."]
        ));
        assert!(unresolved_measurement_pair(
            REQUEST,
            [
                iris,
                "With warm cache, Iris median query latency is 14 milliseconds.",
                hazel
            ]
        ));
        assert!(!unresolved_measurement_pair(REQUEST, [iris, hazel]));
        assert!(!unresolved_measurement_pair(
            REQUEST,
            [
                iris,
                "With warm cache, Iris median query latency is 16.00 ms.",
                hazel
            ]
        ));
        assert!(!unresolved_measurement_pair(
            REQUEST,
            [iris, "Hazel median latency was not recorded.", hazel]
        ));
    }

    #[test]
    fn leaves_joint_values_and_explicit_multiple_scopes_for_normal_review() {
        let a = "Iris and Hazel median query latencies are 16 and 11 milliseconds, respectively.";
        assert!(!unresolved_measurement_pair(
            REQUEST,
            [a, "Hazel median latency was not recorded."]
        ));
        assert!(!unresolved_measurement_pair(
            "Report the Iris and Hazel median query latencies for both revisions.",
            [
                "Iris median query latency is 16 milliseconds.",
                "Iris median query latency is 14 milliseconds."
            ]
        ));
        assert!(!unresolved_measurement_pair(
            REQUEST,
            [
                "Iris median query latency is 16 milliseconds.",
                "Iris median query latency is 0.016 seconds."
            ]
        ));
        assert!(!unresolved_measurement_pair(
            REQUEST,
            [
                "Iris median query latency is 16 milliseconds.",
                "Hazel median throughput was not recorded."
            ]
        ));
    }
}
