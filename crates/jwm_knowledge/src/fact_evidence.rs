//! Short, exact statements that bind a specified feature type, scenario or task.

use std::ops::Range;

mod operations;
mod results;

pub(crate) enum Request {
    Operation(operations::Request),
    Result(results::Request),
    Features { name: String, exhaustive: bool },
    Languages { scenario: Option<String> },
    Dataset { task: String },
}

fn words(text: &str) -> String {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn phrase_position(text: &str, phrase: &str) -> Option<usize> {
    text.match_indices(phrase).find_map(|(start, _)| {
        let left = text[..start].chars().next_back();
        let right = text[start + phrase.len()..].chars().next();
        (left.is_none_or(|ch| !ch.is_alphanumeric())
            && right.is_none_or(|ch| !ch.is_alphanumeric()))
        .then_some(start)
    })
}

impl Request {
    pub(crate) fn parse(question: &str) -> Option<Self> {
        let normalized = words(question);
        let terms = normalized.split_whitespace().collect::<Vec<_>>();
        let [first, rest @ ..] = terms.as_slice() else {
            return None;
        };
        if terms.iter().any(|word| matches!(*word, "not" | "never")) {
            return None;
        }
        if let Some(operation) = operations::Request::parse(&normalized) {
            return Some(Self::Operation(operation));
        }
        if let Some(result) = results::Request::parse(&normalized) {
            return Some(Self::Result(result));
        }
        if matches!(*first, "which" | "what") || terms.starts_with(&["list", "all"]) {
            let exhaustive = rest.first() == Some(&"all");
            let category = if exhaustive { &rest[1..] } else { rest };
            if let Some(at) = category.iter().position(|word| *word == "features")
                && (1..=3).contains(&at)
                && category[..at].iter().all(|word| {
                    !matches!(
                        *word,
                        "the"
                            | "any"
                            | "some"
                            | "different"
                            | "main"
                            | "additional"
                            | "new"
                            | "other"
                    )
                })
                && category[at + 1..]
                    .iter()
                    .any(|word| matches!(*word, "used" | "use"))
            {
                return Some(Self::Features {
                    name: category[..=at].join(" "),
                    exhaustive,
                });
            }
        }
        if matches!(*first, "what" | "which") {
            if let Some(at) = rest.iter().position(|word| *word == "dataset")
                && (2..=5).contains(&at)
                && rest[at + 1..]
                    .iter()
                    .any(|word| matches!(*word, "used" | "use"))
                && !rest[..at]
                    .iter()
                    .any(|word| matches!(*word, "the" | "is" | "are" | "other" | "main"))
            {
                return Some(Self::Dataset {
                    task: rest[..at].join(" "),
                });
            }
            if normalized.contains("scenario")
                && (normalized.contains("language pair") || terms.contains(&"languages"))
            {
                let mut scopes = terms.windows(2).filter(|pair| {
                    matches!(
                        pair,
                        ["under" | "low" | "zero" | "high", "resource" | "resourced"]
                    )
                });
                let scope = scopes.next()?;
                if scopes.next().is_none() {
                    return Some(Self::Languages {
                        scenario: Some(scope.join(" ")),
                    });
                }
            } else if rest.starts_with(&["language", "pair", "is", "evaluated"]) && rest.len() == 4
            {
                return Some(Self::Languages { scenario: None });
            }
        }
        None
    }

    pub(crate) fn can_prioritize_result(&self) -> bool {
        matches!(self, Self::Result(result) if result.can_prioritize())
    }

    pub(crate) fn ambiguity_can_be_proven(&self, question: &str) -> bool {
        let question = words(question);
        match self {
            Self::Features { name, .. } => question.split_once(name).is_some_and(|(_, tail)| {
                tail.split_whitespace().all(|word| {
                    matches!(
                        word,
                        "are"
                            | "were"
                            | "used"
                            | "by"
                            | "the"
                            | "our"
                            | "classifier"
                            | "model"
                            | "paper"
                            | "system"
                            | "do"
                            | "did"
                            | "they"
                            | "use"
                            | "does"
                    )
                })
            }),
            Self::Languages { scenario } => {
                let scope = scenario.as_deref().unwrap_or_default();
                question.split_whitespace().all(|word| {
                    scope.split_whitespace().any(|part| word == part)
                        || matches!(
                            word,
                            "which"
                                | "what"
                                | "language"
                                | "languages"
                                | "pair"
                                | "is"
                                | "are"
                                | "were"
                                | "evaluated"
                                | "in"
                                | "for"
                                | "on"
                                | "the"
                                | "scenario"
                                | "translation"
                                | "transfer"
                                | "do"
                                | "did"
                                | "they"
                                | "test"
                                | "tested"
                        )
                })
            }
            Self::Dataset { .. } => false,
            Self::Operation(_) | Self::Result(_) => true,
        }
    }
}

fn nonevidential(text: &str) -> bool {
    [
        "related work",
        "reference classifier",
        "earlier work",
        "previous work",
        "plan to",
        "would use",
        "might use",
        "could use",
        "not reported",
        "not listed",
        "not available",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
}

fn exemplars(text: &str, name: &str, exhaustive: bool) -> Vec<Range<usize>> {
    let spans = crate::enumeration::sentences(text);
    let mut found = Vec::new();
    for (at, span) in spans.iter().enumerate() {
        let clause = &text[span.clone()];
        let normalized = words(clause);
        let Some(at_name) = phrase_position(&normalized, name) else {
            continue;
        };
        let before = &normalized[..at_name];
        let after = &normalized[at_name + name.len()..];
        let Some(examples) = after.strip_prefix(" such as ") else {
            continue;
        };
        if nonevidential(&normalized)
            || [
                "do not use",
                "does not use",
                "did not use",
                "did not include",
                "do not include",
                "hypothetical",
                "will use",
                "planned features",
            ]
            .iter()
            .any(|marker| phrase_position(before, marker).is_some())
            || examples.split_whitespace().count() < 5
            || !examples.contains(" and ")
            || !clause.contains(',')
            || !(before.contains("use") || before.contains("include") || before.contains("we"))
        {
            continue;
        }
        let preceding = at.checked_sub(1).and_then(|i| spans.get(i));
        let following = spans.get(at + 1);
        let owner_conflict = preceding.is_some_and(|part| {
            let prior = words(&text[part.clone()]);
            prior.contains("related work") && !before.contains("we")
        });
        if owner_conflict {
            continue;
        }
        let closure = following.filter(|next| {
            let note = words(&text[(*next).clone()]);
            note.contains(name)
                && note.starts_with("no other ")
                && !text[span.end..next.start].contains("\n\n")
        });
        if exhaustive && closure.is_none() {
            continue;
        }
        let end = if exhaustive {
            closure.unwrap().end
        } else {
            span.end
        };
        if end - span.start <= 600 {
            found.push(span.start..end);
            if found.len() == 2 {
                break;
            }
        }
    }
    found
}

fn has_language_pair(text: &str) -> bool {
    text.split_whitespace()
        .map(|word| word.trim_matches(|ch: char| !ch.is_alphabetic()))
        .any(|word| {
            let Some((one, two)) = word.split_once(['-', '–', '—']) else {
                return false;
            };
            [one, two].iter().all(|part| {
                (3..=35).contains(&part.len())
                    && part.chars().next().is_some_and(char::is_uppercase)
                    && part.chars().all(char::is_alphabetic)
            })
        })
}

fn scenario_languages(text: &str, scenario: &str) -> Vec<Range<usize>> {
    let spans = crate::enumeration::sentences(text);
    let mut found = Vec::new();
    for (at, span) in spans.iter().enumerate() {
        let clause = &text[span.clone()];
        let normalized = words(clause);
        let Some(at_scope) = phrase_position(&normalized, scenario) else {
            continue;
        };
        if normalized[..at_scope]
            .split_whitespace()
            .next_back()
            .is_some_and(|word| matches!(word, "not" | "non"))
            || nonevidential(&normalized)
            || (normalized.contains("earlier") && normalized.contains("work"))
        {
            continue;
        }
        let binding = |phrase: &str| {
            let normalized = words(phrase);
            has_language_pair(phrase)
                && !nonevidential(&normalized)
                && ![
                    "not evaluate",
                    "not evaluated",
                    "not tested",
                    "would evaluate",
                    "will evaluate",
                    "hypothetical",
                ]
                .iter()
                .any(|marker| phrase_position(&normalized, marker).is_some())
                && (normalized.contains("evaluat")
                    || normalized.contains("parallel corpus")
                    || normalized.contains("translating"))
        };
        let end = if binding(clause) {
            span.end
        } else if let Some(next) = spans.get(at + 1)
            && normalized.contains("languages")
            && binding(&text[next.clone()])
            && !text[span.end..next.start].contains("\n\n")
        {
            next.end
        } else {
            continue;
        };
        if end - span.start <= 600 {
            found.push(span.start..end);
            if found.len() == 2 {
                break;
            }
        }
    }
    found
}

pub(crate) fn task_alias(text: &str, task: &str) -> Result<Option<String>, &'static str> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = joined.to_ascii_lowercase();
    let marker = format!("{task} (");
    let mut matches = lower.match_indices(&marker).filter_map(|(start, _)| {
        if lower[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            return None;
        }
        let rest = &joined[start + marker.len()..];
        let (acronym, _) = rest.split_once(')')?;
        ((2..=8).contains(&acronym.len()) && acronym.bytes().all(|byte| byte.is_ascii_uppercase()))
            .then_some(acronym.to_ascii_lowercase())
    });
    let Some(first) = matches.next() else {
        return Ok(None);
    };
    if matches.any(|candidate| candidate != first) {
        return Err("Conflicting task abbreviations");
    }
    Ok(Some(first))
}

fn dataset(text: &str, task: &str, alias: Option<&str>) -> Vec<Range<usize>> {
    let spans = crate::enumeration::sentences(text);
    let mut found = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let clause = words(&text[span.clone()]);
        if nonevidential(&clause)
            || [
                "hypothetical",
                "not used",
                "would be",
                "will be",
                "proposed dataset",
            ]
            .iter()
            .any(|marker| phrase_position(&clause, marker).is_some())
            || ![Some(task), alias].into_iter().flatten().any(|label| {
                clause.contains(&format!("for {label} is "))
                    || clause.contains(&format!("{label} dataset is "))
            })
        {
            continue;
        }
        let start = if clause.contains("corpus") || clause.contains("dataset") {
            span.start
        } else if clause.contains("while that for ")
            && let Some(prior) = index.checked_sub(1).and_then(|i| spans.get(i))
            && !text[prior.end..span.start].contains("\n\n")
        {
            let antecedent = words(&text[prior.clone()]);
            if nonevidential(&antecedent)
                || !(antecedent.contains("corpus used for")
                    || antecedent.contains("dataset used for"))
            {
                continue;
            }
            prior.start
        } else {
            continue;
        };
        if span.end - start <= 600 {
            found.push(start..span.end);
            if found.len() == 2 {
                break;
            }
        }
    }
    found
}

pub(crate) fn proofs(text: &str, request: &Request, alias: Option<&str>) -> Vec<Range<usize>> {
    match request {
        Request::Result(result) => results::proofs(text, result),
        Request::Operation(operation) => operations::proofs(text, operation),
        Request::Features { name, exhaustive } => exemplars(text, name, *exhaustive),
        Request::Languages {
            scenario: Some(scenario),
        } => scenario_languages(text, scenario),
        Request::Languages { scenario: None } => [
            "under resourced",
            "low resource",
            "zero resource",
            "zero resourced",
            "high resource",
        ]
        .into_iter()
        .flat_map(|scope| scenario_languages(text, scope))
        .take(2)
        .collect(),
        Request::Dataset { task } => dataset(text, task, alias),
    }
}

/// A compact proof can replace a cut-off optional window if the
/// discarded prefix belongs to a preceding physical section.
pub(crate) fn starts_numbered_section(text: &str, request: &Request) -> bool {
    let Request::Languages {
        scenario: Some(scenario),
    } = request
    else {
        return false;
    };
    let mut lines = text.lines();
    let Some(number) = lines.next() else {
        return false;
    };
    let number = number.trim_end_matches('.');
    if number.is_empty()
        || !number
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    let Some(heading) = lines.next() else {
        return false;
    };
    heading.len() <= 120 && phrase_position(&words(heading), scenario).is_some()
}

pub(crate) fn explicitly_unavailable(text: &str, request: &Request) -> bool {
    let normalized = words(text);
    match request {
        Request::Operation(operation) => operations::explicitly_unavailable(text, operation),
        Request::Result(result) => results::explicitly_unavailable(text, result),
        Request::Features { name, exhaustive } => {
            normalized.contains(name)
                && (normalized.contains("current classifier feature inventory is not reported")
                    || *exhaustive
                        && (normalized.contains("not exhaustive")
                            || normalized.contains("remaining features are not listed")))
        }
        Request::Languages {
            scenario: Some(scenario),
        } => {
            normalized.contains(scenario)
                && (normalized.contains("language pair is not reported")
                    || normalized.contains("language pair was not reported"))
        }
        Request::Languages { scenario: None } | Request::Dataset { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_keep_scope_and_do_not_become_an_exhaustive_list() {
        let q = Request::parse("What are the features?").is_none();
        assert!(q);
        let examples = "The authors use lexical boundary features such as prefixes, suffixes and token shapes.";
        let request = Request::parse("What lexical boundary features are used?").unwrap();
        assert_eq!(
            &proofs(examples, &request, None)[..],
            std::slice::from_ref(&(0..examples.len()))
        );
        let all = Request::parse("List all lexical boundary features used by the model.").unwrap();
        assert!(proofs(examples, &all, None).is_empty());
        let complete = format!("{examples} No other lexical boundary features are used.");
        assert_eq!(
            &proofs(&complete, &all, None)[..],
            std::slice::from_ref(&(0..complete.len()))
        );
    }

    #[test]
    fn ties_language_results_and_dataset_aliases_to_the_requested_role() {
        let q = Request::parse("Which languages are tested in the low-resource scenario?").unwrap();
        let source = "Under low-resource translation we evaluate English-Finnish. Under zero-resource translation we evaluate English-Estonian.";
        let range = proofs(source, &q, None);
        assert_eq!(range.len(), 1);
        assert!(source[range[0].clone()].contains("English-Finnish"));
        let q = Request::parse("What Named Entity Recognition dataset is used?").unwrap();
        assert_eq!(
            task_alias("Named Entity Recognition (NER)", "named entity recognition")
                .unwrap()
                .as_deref(),
            Some("ner")
        );
        assert!(proofs("The corpus for SA is Tide.", &q, Some("ner")).is_empty());
        let evidence = "The corpus for NER is Meridian.";
        assert_eq!(
            &proofs(evidence, &q, Some("ner"))[..],
            std::slice::from_ref(&(0..evidence.len()))
        );
    }
    #[test]
    fn rejects_negated_roles_and_conflicting_or_partial_aliases() {
        let q = Request::parse("What lexical boundary features are used?").unwrap();
        assert!(proofs("We do not use lexical boundary features such as prefixes, suffixes and token shapes.", &q, None).is_empty());
        let q = Request::parse("Which language pair is evaluated in the low-resource scenario?")
            .unwrap();
        assert!(
            proofs(
                "For the low-resource scenario we do not evaluate English-Finnish.",
                &q,
                None
            )
            .is_empty()
        );
        let q = Request::parse("What Named Entity Recognition dataset is used?").unwrap();
        assert!(proofs("The hypothetical corpus for NER is Tide.", &q, Some("ner")).is_empty());
        assert_eq!(
            task_alias(
                "Unnamed Entity Recognition (NER)",
                "named entity recognition"
            ),
            Ok(None)
        );
        assert!(
            task_alias(
                "Named Entity Recognition (NER). Named Entity Recognition (NEX).",
                "named entity recognition"
            )
            .is_err()
        );
    }
}
