//! Evidence for measured quantities explicitly reported in original prose.

use std::ops::Range;

use crate::enumeration::sentences;

use super::phrase_position;

pub(crate) enum Request {
    Extreme {
        direction: String,
        metric: String,
        owner: Option<String>,
    },
    BestModel {
        metric: String,
        family_and_dataset: Option<(String, String)>,
    },
    Gain {
        intervention: String,
        metrics: Vec<String>,
        fixed: String,
        dataset: String,
    },
}

impl Request {
    pub(super) fn parse(question: &str) -> Option<Self> {
        if let Some(tail) = question.strip_prefix("how much did adding only ") {
            let (intervention, outcome) = tail.split_once(" improve ")?;
            let (metrics, scope) = outcome.split_once(" with ")?;
            let (fixed, dataset) = scope.split_once(" fixed on ")?;
            let intervention = without_article(intervention);
            let metrics: Vec<_> = metrics
                .split(" and ")
                .map(metric_name)
                .collect::<Option<_>>()?;
            return (!intervention.is_empty() && !dataset.is_empty() && metrics.len() <= 3).then(
                || Self::Gain {
                    intervention: intervention.to_owned(),
                    metrics,
                    fixed: fixed.to_owned(),
                    dataset: dataset.to_owned(),
                },
            );
        }
        if let Some(tail) = question.strip_prefix("what average ") {
            let (metric, rest) = tail.split_once(" score did the ")?;
            let rest = rest
                .strip_prefix("strongest ")
                .or_else(|| rest.strip_prefix("best "))?;
            let (family, dataset) = rest.split_once(" model achieve on ")?;
            let metric = metric_name(metric)?;
            return (!family.is_empty() && !dataset.is_empty()).then(|| Self::BestModel {
                metric,
                family_and_dataset: Some((family.to_owned(), dataset.to_owned())),
            });
        }
        let body = question
            .strip_prefix("what was ")
            .or_else(|| question.strip_prefix("what is "))?;
        if let Some(metric) = without_article(body)
            .strip_suffix(" score of the highest performing model")
            .or_else(|| without_article(body).strip_suffix(" score of the best performing model"))
        {
            return Some(Self::BestModel {
                metric: metric_name(metric)?,
                family_and_dataset: None,
            });
        }
        let (result, owner) = if let Some((result, owner)) = body.split_once(" score of ") {
            (without_article(result), Some(without_article(owner)))
        } else if let Some(result) = body.strip_prefix("their ") {
            (result, None)
        } else if let Some((owner, result)) = body.split_once(" s ") {
            (result, Some(owner))
        } else {
            (body.strip_prefix("the ")?, None)
        };
        let (direction, metric) = result.split_once(' ')?;
        if !matches!(direction, "highest" | "lowest" | "maximum" | "minimum")
            || owner.is_some_and(|name| !(1..=5).contains(&name.split_whitespace().count()))
        {
            return None;
        }
        Some(Self::Extreme {
            direction: direction.to_owned(),
            metric: metric_name(metric.strip_suffix(" score").unwrap_or(metric))?,
            owner: owner.map(str::to_owned),
        })
    }

    pub(super) fn can_prioritize(&self) -> bool {
        matches!(self, Self::BestModel { .. } | Self::Gain { .. })
    }
}

fn without_article(text: &str) -> &str {
    text.strip_prefix("the ").unwrap_or(text)
}

fn metric_name(metric: &str) -> Option<String> {
    const METRICS: &str = "recall|precision|accuracy|f1|macro f1|micro f1|mrr|rouge|rouge 1|rouge 2|rouge l|bleu|loss|wer|error rate|latency";
    METRICS
        .split('|')
        .any(|label| label == metric)
        .then(|| metric.to_owned())
}

fn has(text: &str, phrase: &str) -> bool {
    phrase_position(text, phrase).is_some()
}

fn any(text: &str, alternatives: &str) -> bool {
    alternatives.split('|').any(|phrase| has(text, phrase))
}

fn after<'a>(text: &'a str, phrase: &str) -> Option<(&'a str, &'a str)> {
    let start = phrase_position(text, phrase)?;
    Some((&text[..start], text[start + phrase.len()..].trim_start()))
}

fn numerical_words(text: &str) -> String {
    text.split(|ch: char| !ch.is_alphanumeric() && ch != '.' && ch != '%')
        .map(|term| term.trim_matches('.'))
        .filter(|term| !term.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn numeric(text: &str) -> bool {
    let value = text.strip_suffix('%').unwrap_or(text);
    let mut groups = value.split('.');
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    value.len() <= 16
        && groups.next().is_some_and(digits)
        && groups.next().is_none_or(digits)
        && groups.next().is_none()
}

fn starts_with_value(tail: &str) -> bool {
    let mut tokens = tail.split_whitespace();
    tokens.next().is_some_and(numeric)
        && !tokens.next().is_some_and(|next| {
            matches!(
                next,
                "batch" | "batches" | "fold" | "folds" | "epoch" | "epochs" | "or" | "to"
            )
        })
}

fn observed(clause: &str) -> bool {
    !any(
        clause,
        "did not|does not|didn t|would achieve|might achieve|could achieve|could reach|may reach|expects to|we expect|expected to|will achieve|proposed evaluation|target value|previous work|previously reported|hypothetical",
    )
}

fn owns_result(head: &str, owner: Option<&str>) -> bool {
    if any(
        head,
        "competitor|baseline|reference model|prototype|earlier|prior",
    ) {
        return false;
    }
    owner.map_or_else(
        || {
            any(
                head,
                "our model|our system|our method|our approach|we achieved|we obtained|we recorded",
            ) || head
                .split_whitespace()
                .collect::<Vec<_>>()
                .windows(3)
                .any(|terms| {
                    matches!(
                        terms,
                        ["our", _, "system" | "model" | "method" | "approach"]
                    )
                })
        },
        |name| has(head, name),
    )
}

fn extreme(clause: &str, direction: &str, metric: &str, owner: Option<&str>) -> bool {
    ["score of", "score was", "score is", "of", "was", "is"]
        .iter()
        .any(|link| {
            after(clause, &format!("{direction} {metric} {link}"))
                .is_some_and(|(head, tail)| owns_result(head, owner) && starts_with_value(tail))
        })
}

fn best_model(clause: &str, metric: &str) -> bool {
    let Some((head, tail)) = ["achieves", "achieved", "obtains", "obtained", "recorded"]
        .iter()
        .find_map(|verb| after(clause, verb))
    else {
        return false;
    };
    owns_result(head, None)
        && any(
            tail,
            "state of the art|best result|highest reported|highest result|ranked first",
        )
        && (after(tail, &format!("{metric} score of"))
            .is_some_and(|(_, value)| starts_with_value(value))
            || after(tail, &format!("average of {metric}")).is_some_and(|(value, _)| {
                value.split_whitespace().next_back().is_some_and(numeric)
            }))
}

fn same_model_average(
    previous: &str,
    clause: &str,
    metric: &str,
    family: &str,
    dataset: &str,
) -> bool {
    let Some((head, rank)) = after(previous, "was the") else {
        return false;
    };
    let Some((start, _)) = head.rmatch_indices(family).find(|(start, _)| {
        head[..*start]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_alphanumeric())
            && phrase_position(&head[*start..], family) == Some(0)
    }) else {
        return false;
    };
    let owner = head[start..].trim();
    if !observed(previous)
        || owner.split_whitespace().count() > 4
        || !has(head, dataset)
        || !has(clause, dataset)
        || !any(rank, "strongest evaluated|best performing|highest scoring")
        || !has(rank, metric)
    {
        return false;
    }
    let Some(tail) = clause
        .strip_prefix(owner)
        .and_then(|rest| rest.strip_prefix(' '))
    else {
        return false;
    };
    let Some(result) = ["achieved ", "achieves ", "obtained ", "recorded "]
        .iter()
        .find_map(|verb| tail.strip_prefix(verb))
    else {
        return false;
    };
    after(result, &format!("average of {metric}"))
        .or_else(|| after(result, &format!("average {metric}")))
        .is_some_and(|(_, measure)| {
            measure
                .split_whitespace()
                .take_while(|word| *word != "on")
                .last()
                .is_some_and(numeric)
        })
}

fn controlled_delta(
    clause: &str,
    intervention: &str,
    metrics: &[String],
    fixed: &str,
    dataset: &str,
) -> bool {
    let Some((setup, changes)) = after(clause, &format!("adding only the {intervention}"))
        .or_else(|| after(clause, &format!("adding only {intervention}")))
    else {
        return false;
    };
    has(setup, "fixed")
        && has(setup, fixed)
        && has(setup, dataset)
        && any(changes, "improved|increased")
        && metrics.iter().all(|metric| {
            after(changes, &format!("{metric} by")).is_some_and(|(_, value)| {
                let mut tokens = value.split_whitespace();
                tokens.next().is_some_and(|number| {
                    numeric(number)
                        && (number.ends_with('%')
                            || match tokens.next() {
                                Some("percent" | "points") => true,
                                Some("percentage") => tokens.next() == Some("points"),
                                _ => false,
                            })
                })
            })
        })
}

pub(super) fn proofs(text: &str, request: &Request) -> Vec<Range<usize>> {
    let spans = sentences(text);
    let mut proofs = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let clause = numerical_words(&text[span.clone()]);
        if !observed(&clause) {
            continue;
        }
        let start = match request {
            Request::Extreme {
                direction,
                metric,
                owner,
            } if extreme(&clause, direction, metric, owner.as_deref()) => span.start,
            Request::BestModel {
                metric,
                family_and_dataset: None,
            } if best_model(&clause, metric) => span.start,
            Request::BestModel {
                metric,
                family_and_dataset: Some((family, dataset)),
            } => {
                let Some(previous) = index.checked_sub(1).and_then(|at| spans.get(at)) else {
                    continue;
                };
                if text[previous.end..span.start].contains("\n\n")
                    || !same_model_average(
                        &numerical_words(&text[previous.clone()]),
                        &clause,
                        metric,
                        family,
                        dataset,
                    )
                {
                    continue;
                }
                previous.start
            }
            Request::Gain {
                intervention,
                metrics,
                fixed,
                dataset,
            } if controlled_delta(&clause, intervention, metrics, fixed, dataset) => span.start,
            _ => continue,
        };
        if span.end - start <= 600 {
            proofs.push(start..span.end);
            if proofs.len() == 2 {
                break;
            }
        }
    }
    proofs
}

pub(super) fn explicitly_unavailable(text: &str, request: &Request) -> bool {
    let Request::Extreme {
        direction,
        metric,
        owner: Some(owner),
    } = request
    else {
        return false;
    };
    let mut projected = false;
    sentences(text).into_iter().any(|span| {
        let clause = numerical_words(&text[span]);
        if projected && any(&clause, "proposed target|evaluation has not been run") {
            return true;
        }
        projected = has(&clause, owner)
            && has(&clause, &format!("{direction} {metric} score"))
            && any(
                &clause,
                "expect|proposed evaluation|would achieve|aim to achieve",
            );
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extremum_requires_an_authored_value_for_the_requested_metric() {
        let request = Request::parse("what was their highest recall score").unwrap();
        let observed = "In batch 3 our Grove system achieved its highest recall score of 0.81, with precision 0.32.";
        assert_eq!(
            &proofs(observed, &request)[..],
            std::slice::from_ref(&(0..observed.len()))
        );
        for text in [
            "Our system achieved one recall score of 0.81.",
            "Our system achieved the highest recall in batch 3.",
            "Our system could achieve the highest recall score of 0.81.",
            "The competitor achieved the highest recall score of 0.81.",
        ] {
            assert!(proofs(text, &request).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_rank_and_measurement_cannot_be_joined_across_models() {
        let request = Request::parse(
            "what average rouge score did the strongest grove model achieve on birchnews",
        )
        .unwrap();
        let source = "On BirchNews, Grove-Large was the strongest evaluated model by average ROUGE. Grove-Small achieved an average ROUGE of 30.21 on BirchNews.";
        assert!(proofs(source, &request).is_empty());
        let actual = source.replace("Grove-Small", "Grove-Large");
        assert_eq!(
            &proofs(&actual, &request)[..],
            std::slice::from_ref(&(0..actual.len()))
        );
    }
}
