//! Native passages that bind an operation to its named component.

use std::ops::Range;

use super::{phrase_position, words};
use crate::enumeration::sentences;

const MAX_PROOF_BYTES: usize = 600;

enum Operation {
    Training,
    Tokenization,
    Algorithm { input: bool },
    ObjectiveAndPairs,
}

pub(crate) struct Request {
    actor: String,
    operation: Operation,
    deployed: bool,
}

impl Request {
    pub(super) fn parse(question: &str) -> Option<Self> {
        let (actor, operation) = if let Some(how) = question.strip_prefix("how ") {
            let (verb, rest) = how.split_once(' ')?;
            // A malformed copula can still name the component and operation.
            if !matches!(verb, "is" | "are" | "was" | "were" | "id") {
                return None;
            }
            let (actor, action) = rest.rsplit_once(' ')?;
            if !matches!(action, "trained" | "constructed" | "built" | "learned") {
                return None;
            }
            (actor, Operation::Training)
        } else if let Some(actor) = question.strip_prefix("what objective trains ") {
            (
                actor.strip_suffix(" and how are positive and negative pairs defined")?,
                Operation::ObjectiveAndPairs,
            )
        } else {
            let (actor, operation) = if let Some(actor) = question
                .strip_prefix("what tokenization method does ")
                .or_else(|| question.strip_prefix("which tokenization method does "))
            {
                (actor, Operation::Tokenization)
            } else if let Some(actor) =
                question.strip_prefix("which classifier and input representation does ")
            {
                (actor, Operation::Algorithm { input: true })
            } else {
                (
                    question
                        .strip_prefix("which classifier does ")
                        .or_else(|| question.strip_prefix("which algorithm does "))?,
                    Operation::Algorithm { input: false },
                )
            };
            let actor = actor.strip_suffix(" in the reported run").unwrap_or(actor);
            (actor.strip_suffix(" use")?, operation)
        };
        let actor = actor.strip_prefix("the ").unwrap_or(actor);
        let deployed = actor.starts_with("deployed ");
        let actor = actor.strip_prefix("deployed ").unwrap_or(actor);
        let connectors = "a an and are by does for from in is of or the to used using was with";
        let generic = "classifier classifiers component components encoder encoders model models network networks scorer scorers system systems it they this that those them";
        let terms = actor.split_whitespace();
        if !(1..=5).contains(&terms.clone().count())
            || terms.clone().any(|word| has(connectors, word))
            || has(generic, actor) && !actor.contains(' ')
        {
            return None;
        }
        Some(Self {
            actor: actor.to_owned(),
            operation,
            deployed,
        })
    }
}

fn normalized(text: &str) -> String {
    // Join discretionary line-break hyphens only for matching. Proofs retain the native bytes.
    words(&text.replace("-\n", ""))
}

fn has(text: &str, phrase: &str) -> bool {
    phrase_position(text, phrase).is_some()
}

fn after<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let start = phrase_position(text, phrase)?;
    Some(text[start + phrase.len()..].trim_start())
}

fn any(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| has(text, marker))
}

fn unavailable(text: &str) -> bool {
    any(
        text,
        &[
            "not recorded",
            "not reported",
            "not specified",
            "not documented",
        ],
    )
}

fn hypothetical(text: &str) -> bool {
    const MARKERS: &str = "may|might|can use|could|would|will use|plan to|propose to train|did not|does not|do not|hypothetical";
    MARKERS.split('|').any(|marker| has(text, marker)) || unavailable(text)
}

fn earlier_phase(text: &str, actor: &str) -> bool {
    any(
        text,
        &[
            "prototype",
            "earlier",
            "prior work",
            "previous work",
            "reference implementation",
        ],
    ) || ["prior", "legacy", "reference"]
        .iter()
        .any(|phase| has(text, &format!("{phase} {actor}")))
}

fn headings_or_paragraph_break(raw: &str) -> bool {
    raw.contains("\n\n")
        || raw.lines().skip(1).any(|line| {
            let Some(label) = line.split_whitespace().next() else {
                return false;
            };
            let number = label.trim_end_matches('.');
            !number.is_empty()
                && number.len() <= 8
                && (number.contains('.') || line.trim() == label)
                && number
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

fn immediate_method(tail: &str) -> &str {
    let end = [" while ", " whereas ", " but ", " and then "]
        .iter()
        .filter_map(|connector| tail.find(connector))
        .min()
        .unwrap_or(tail.len());
    &tail[..end]
}

fn training_method(clause: &str, actor: &str) -> bool {
    let mechanism = ["train", "trained"]
        .into_iter()
        .find_map(|verb| {
            ["the ", "a ", ""]
                .into_iter()
                .find_map(|article| after(clause, &format!("{verb} {article}{actor}")))
        })
        .or_else(|| after(clause, &format!("{actor} is trained")))
        .or_else(|| after(clause, &format!("{actor} was trained")));
    mechanism.map(immediate_method).is_some_and(|method| {
        any(method, &["by", "using", "with"])
            && !any(method, &["without", "no loss", "not using", "neither"])
            && any(
                method,
                &["loss", "objective", "optimizer", "minimizing", "maximizing"],
            )
    })
}

fn construction_end(
    clause: &str,
    actor: &str,
    next: impl Fn(usize) -> Option<(String, usize)>,
) -> Option<usize> {
    let definition = after(clause, &format!("{actor} is"))?;
    if !any(definition, &["lexicon", "dictionary", "vocabulary"])
        || !any(
            definition,
            &[
                "gathered from",
                "built from",
                "constructed from",
                "collected from",
            ],
        )
    {
        return None;
    }
    let (step, end) = next(1)?;
    // An intervening sentence must describe collection for this construction.
    let (step, end) = if step.starts_with("they then ") {
        (step, end)
    } else if any(
        &step,
        &[
            "researchers asked",
            "annotators labeled",
            "annotators labelled",
        ],
    ) && !hypothetical(&step)
    {
        next(2)?
    } else {
        return None;
    };
    let output = ["to derive", "to construct", "to create", "to produce"]
        .iter()
        .find_map(|action| after(&step, action))?;
    let named_output = any(output, &["lexicon", "dictionary", "vocabulary"]);
    (step.starts_with("they then ")
        && !hypothetical(&step)
        && any(&step, &["multiplied", "combined", "aggregated"])
        && (!named_output
            || has(output, actor)
            || ["the lexicon", "the dictionary", "the vocabulary"]
                .iter()
                .any(|name| output.starts_with(name))))
    .then_some(end)
}

pub(super) fn proofs(text: &str, request: &Request) -> Vec<Range<usize>> {
    let spans = sentences(text);
    let actor = &request.actor;
    let deployed_actor = format!("deployed {actor}");
    let mut found = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let raw = &text[span.clone()];
        let clause = normalized(raw.split(';').next().unwrap_or(raw));
        if hypothetical(&clause) || earlier_phase(&clause, actor) || !has(&clause, actor) {
            continue;
        }
        let next = |offset: usize| {
            let next = spans.get(index + offset)?;
            let previous = &spans[index + offset - 1];
            (!headings_or_paragraph_break(&text[previous.end..next.end]))
                .then(|| (normalized(&text[next.clone()]), next.end))
        };
        let deployed = has(&clause, &deployed_actor)
            || raw
                .lines()
                .take_while(|line| line.len() < 100)
                .any(|line| any(&words(line), &["deployed configuration", "deployed system"]));
        if request.deployed && !deployed {
            continue;
        }
        let use_method = || {
            after(&clause, &format!("{actor} uses"))
                .map(immediate_method)
                .filter(|method| !any(method, &["neither", "no tokenizer", "no classifier"]))
        };
        let end = match &request.operation {
            Operation::Training if training_method(&clause, actor) => Some(span.end),
            Operation::Training => construction_end(&clause, actor, next),
            Operation::Tokenization => use_method()
                .filter(|method| {
                    any(
                        method,
                        &[
                            "tokenization",
                            "tokenizer",
                            "wordpiece",
                            "byte pair encoding",
                        ],
                    )
                })
                .map(|_| span.end),
            Operation::Algorithm { input } => use_method()
                .filter(|method| {
                    any(
                        method,
                        &[
                            "support vector machine",
                            "regression",
                            "naive bayes",
                            "random forest",
                            "decision tree",
                            "nearest neighbor",
                            "neural network",
                            "classifier",
                        ],
                    )
                })
                .and_then(|method| {
                    if *input {
                        next(1)
                            .filter(|(role, _)| {
                                (role.starts_with(&format!("the {actor} input is "))
                                    || role.starts_with("its input is ")
                                        && !any(
                                            method,
                                            &["from the", "by the", "alongside", "and the"],
                                        ))
                                    && !hypothetical(role)
                            })
                            .map(|(_, end)| end)
                    } else {
                        Some(span.end)
                    }
                }),
            Operation::ObjectiveAndPairs => after(&clause, &format!("{actor} minimizes"))
                .filter(|method| any(method, &["objective", "loss"]))
                .and_then(|_| next(1))
                .filter(|(pairs, _)| {
                    !hypothetical(pairs)
                        && [
                            "a matched ",
                            "matched ",
                            "a matching ",
                            "matching ",
                            "positive pairs ",
                        ]
                        .iter()
                        .any(|start| pairs.starts_with(start))
                        && any(
                            pairs,
                            &[
                                "pair is positive",
                                "pairs are positive",
                                "positive pairs are",
                            ],
                        )
                        && any(
                            pairs,
                            &[
                                "are negatives",
                                "are negative",
                                "is negative",
                                "is a negative",
                            ],
                        )
                })
                .map(|(_, end)| end),
        };
        if let Some(end) = end.filter(|end| end - span.start <= MAX_PROOF_BYTES) {
            found.push(span.start..end);
            if found.len() == 2 {
                break;
            }
        }
    }
    found
}

pub(super) fn explicitly_unavailable(text: &str, request: &Request) -> bool {
    let properties = match request.operation {
        Operation::Tokenization => ["tokenization method", "tokenizer"],
        Operation::Algorithm { .. } => ["algorithm", "classifier"],
        Operation::Training => ["training method", "training procedure"],
        Operation::ObjectiveAndPairs => ["training objective", "training loss"],
    };
    sentences(text).into_iter().any(|span| {
        let clause = normalized(&text[span]);
        properties.iter().any(|property| {
            after(&clause, &format!("{} {property}", request.actor)).is_some_and(unavailable)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_pdf_line_wrap_without_modifying_the_source() {
        let request = Request::parse("how is relevance scorer trained").unwrap();
        let text =
            "We trained the rele-\nvance scorer by classifying document pairs using a hinge loss.";
        assert_eq!(
            &proofs(text, &request)[..],
            std::slice::from_ref(&(0..text.len()))
        );
        let foreign = "We trained the relevance scorer on documents while the passage scorer was trained with hinge loss.";
        assert!(proofs(foreign, &request).is_empty());
        let prototype =
            "Deployed system\nThe prototype relevance scorer was trained using hinge loss.";
        let deployed = Request::parse("how is the deployed relevance scorer trained").unwrap();
        assert!(proofs(prototype, &deployed).is_empty());
        let legacy = "Deployed system\nThe prior relevance scorer was trained using hinge loss.";
        assert!(proofs(legacy, &deployed).is_empty());
        assert!(Request::parse("how is it trained").is_none());
    }

    #[test]
    fn companion_roles_do_not_cross_a_new_section_or_an_actor_switch() {
        let request = Request::parse(
            "what objective trains the retrieval encoder and how are positive and negative pairs defined",
        )
        .unwrap();
        let foreign = "The retrieval encoder minimizes the InfoNCE objective.\n4.2 Query training\nA matched document-query pair is positive; other documents are negative.";
        assert!(proofs(foreign, &request).is_empty());
        let foreign = "The retrieval encoder minimizes InfoNCE loss. For the query encoder, a matching pair is positive; other documents are negatives.";
        assert!(proofs(foreign, &request).is_empty());

        let request = Request::parse("how was emberlex trained").unwrap();
        let foreign = "Emberlex is a lexicon built from a shared corpus. The Cinderlex team introduced a different task. They then multiplied matrices to derive their scores.";
        assert!(proofs(foreign, &request).is_empty());
        let foreign = "Emberlex is a lexicon built from a shared corpus. Researchers asked Cinderlex participants for ratings. They then multiplied matrices to derive the Cinderlex lexicon.";
        assert!(proofs(foreign, &request).is_empty());
    }
}
