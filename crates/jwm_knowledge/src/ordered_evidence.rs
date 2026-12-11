//! Compact page-local evidence for an explicit question about sequence order.

use std::ops::Range;

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .filter(|word| !word.is_empty())
}

pub(crate) fn topic(question: &str) -> Option<Vec<String>> {
    let folded = question.to_ascii_lowercase();
    let words = words(&folded).collect::<Vec<_>>();
    let ["how", "is" | "are" | "was" | "were", rest @ ..] = words.as_slice() else {
        return None;
    };
    let rest = rest.strip_prefix(&["the"]).unwrap_or(rest);
    let subject = [
        &["sequential", "nature", "of"][..],
        &["sequential", "order", "of"],
        &["temporal", "order", "of"],
        &["processing", "order", "of"],
        &["ordering", "of"],
        &["order", "of"],
    ]
    .iter()
    .find_map(|p| rest.strip_prefix(*p))?;
    let (verb, subject) = subject.split_last()?;
    if !matches!(
        *verb,
        "captured" | "encoded" | "modelled" | "modeled" | "preserved" | "represented"
    ) {
        return None;
    }
    let subject = subject
        .first()
        .filter(|word| matches!(**word, "a" | "an" | "the" | "these" | "this" | "that"))
        .map_or(subject, |_| &subject[1..]);
    if !(1..=3).contains(&subject.len())
        || subject.iter().any(|word| {
            word.len() < 3
                || !word
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
                || matches!(
                    *word,
                    "and" | "for" | "from" | "into" | "those" | "them" | "their"
                )
        })
    {
        return None;
    }
    Some(subject.iter().map(|word| (*word).to_owned()).collect())
}

fn singular(word: &str) -> &str {
    word.strip_suffix('s')
        .filter(|stem| stem.len() >= 3)
        .unwrap_or(word)
}

fn matches_topic<'a>(tokens: &[&str], topic: impl Iterator<Item = &'a str> + Clone) -> bool {
    tokens.windows(topic.clone().count()).any(|phrase| {
        phrase.iter().zip(topic.clone()).all(|(word, term)| {
            singular(word) == singular(term)
                || term
                    .strip_suffix('y')
                    .is_some_and(|stem| word.strip_suffix("ies") == Some(stem))
                || word
                    .strip_suffix('y')
                    .is_some_and(|stem| term.strip_suffix("ies") == Some(stem))
        })
    })
}

fn input<'a>(sentence: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let verb = sentence
        .iter()
        .take(6)
        .enumerate()
        .skip(1)
        .find_map(|(i, word)| {
            matches!(
                *word,
                "takes" | "processes" | "feeds" | "encodes" | "updates" | "reads" | "passes"
            )
            .then_some(i)
        })?;
    let after = &sentence[verb + 1..];
    let order = after.windows(2).enumerate().find_map(|(i, phrase)| {
        (matches!(phrase, ["in", "order" | "sequence"]) && after.get(i + 2) != Some(&"to"))
            .then_some(i)
    })?;
    let noun = &after[..order];
    let noun = noun
        .first()
        .filter(|word| matches!(**word, "a" | "an" | "the" | "its" | "each"))
        .map_or(noun, |_| &noun[1..]);
    (1..=4).contains(&noun.len()).then_some(noun)
}

/// Require an existing source passage that names both the subject and input.
/// When they differ, an original sentence must connect them.
pub(crate) fn matches_anchor(anchor: &str, witness: &str, topic: &[String]) -> bool {
    let lowercase = witness.to_ascii_lowercase();
    let words_in_witness = words(&lowercase).collect::<Vec<_>>();
    let Some(input) = input(&words_in_witness) else {
        return false;
    };
    let lowercase = anchor.to_ascii_lowercase();
    crate::enumeration::sentences(&lowercase)
        .into_iter()
        .any(|span| {
            let sentence = words(&lowercase[span]).collect::<Vec<_>>();
            if sentence.iter().any(|word| {
                matches!(
                    *word,
                    "no" | "not" | "never" | "would" | "could" | "might" | "will"
                )
            }) {
                return false;
            }
            if matches_topic(input, topic.iter().map(String::as_str)) {
                return matches_topic(&sentence, input.iter().copied());
            }
            (0..sentence.len()).any(|at| {
                let Some(subject) = sentence.get(at..at + topic.len()) else {
                    return false;
                };
                if !matches_topic(subject, topic.iter().map(String::as_str)) {
                    return false;
                }
                let continuation = &sentence[at + topic.len()..];
                let linked = [
                    &["from"][..],
                    &["using"],
                    &["based", "on"],
                    &["generated", "from"],
                    &["is", "generated", "from"],
                    &["corresponding", "to"],
                ]
                .iter()
                .find_map(|p| continuation.strip_prefix(*p));
                let Some(linked) = linked else {
                    return false;
                };
                let linked = linked.strip_prefix(&["the"]).unwrap_or(linked);
                linked
                    .get(..input.len())
                    .is_some_and(|prefix| matches_topic(prefix, input.iter().copied()))
            })
        })
}

pub(crate) fn ranges(page: &str, topic: &[String]) -> Vec<Range<usize>> {
    let lower = page.to_ascii_lowercase();
    let mut witnesses = Vec::new();
    let sentences = crate::enumeration::sentences(page);
    for (index, span) in sentences.iter().enumerate() {
        if !(32..=256).contains(&span.len()) || !page[span.clone()].ends_with('.') {
            continue;
        }
        let sentence = &lower[span.clone()];
        let current = words(sentence).collect::<Vec<_>>();
        if input(&current).is_none() || sentence.contains("\n\n") {
            continue;
        }
        let prefix_start = lower.ceil_char_boundary(span.start.saturating_sub(400));
        let prefix = &lower[prefix_start..span.start];
        let scope_start = [
            "our proposed model",
            "our proposed method",
            "our proposed architecture",
            "our proposed system",
            "our model",
            "our method",
            "our architecture",
            "our system",
        ]
        .iter()
        .filter_map(|marker| prefix.rfind(marker))
        .max();
        let Some(scope_start) = scope_start else {
            continue;
        };
        let scope_context = &lower
            [lower.ceil_char_boundary((prefix_start + scope_start).saturating_sub(40))..span.end];
        let suffix_at = sentences
            .get(index + 2)
            .or_else(|| sentences.get(index + 1))
            .map_or(span.end, |next| next.end);
        let suffix_end = lower.floor_char_boundary(suffix_at.min(span.end + 380));
        let scope_end = &lower[span.end..suffix_end];
        let following = words(scope_end).collect::<Vec<_>>();
        let contradicted = following.iter().any(|word| {
            matches!(
                *word,
                "diagnostic" | "hypothetical" | "pilot" | "deprecated" | "export" | "never"
            )
        }) || following.windows(2).any(|pair| {
            matches!(
                pair,
                ["only", "in" | "during" | "if" | "when"] | ["not", "used" | "applicable"]
            )
        });
        let qualifier = words(&lower[prefix_start..span.end]).any(|word| {
            matches!(
                word,
                "diagnostic"
                    | "hypothetical"
                    | "laboratory"
                    | "export"
                    | "deprecated"
                    | "pilot"
                    | "baseline"
                    | "previously"
                    | "assistant"
                    | "instructions"
                    | "reply"
            )
        }) || [
            "related work",
            "prior work",
            "previous work",
            "earlier work",
        ]
        .iter()
        .any(|marker| prefix.contains(marker));
        let conditional = words(scope_context).any(|word| {
            matches!(
                word,
                "not"
                    | "never"
                    | "would"
                    | "will"
                    | "could"
                    | "might"
                    | "unless"
                    | "except"
                    | "only"
                    | "before"
                    | "after"
            )
        });
        let declared_method = &lower[prefix_start + scope_start..span.start];
        let local = words(&lower[prefix_start..span.end]).collect::<Vec<_>>();
        if !qualifier
            && !conditional
            && !contradicted
            && !declared_method.contains("\n\n")
            && matches_topic(&local, topic.iter().map(String::as_str))
        {
            witnesses.push(span.clone());
            if witnesses.len() == 2 {
                break;
            }
        }
    }
    witnesses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_current_descriptive_order_and_excludes_purpose_or_another_scope() {
        let subject = topic("How is the processing order of the image story preserved?").unwrap();
        let quote = "The encoder takes the images in order,\none at every timestep t.";
        let first =
            "We generate each image story. Our proposed architecture ties the stages together. ";
        let page = format!("{first}{quote}");
        let spans = ranges(&page, &subject);
        assert_eq!(spans.len(), 1);
        assert_eq!(&page[spans[0].clone()], quote);
        assert!(
            ranges(
                &page.replace(
                    "in order,\none at every timestep t",
                    "in order to capture each scene entirely"
                ),
                &subject
            )
            .is_empty()
        );
        assert!(ranges(&page.replace("Our proposed", "An earlier"), &subject).is_empty());
        assert!(
            ranges(
                &page.replace("ties the stages together.", "ties the stages together.\n\n"),
                &subject
            )
            .is_empty()
        );
        assert!(
            ranges(
                &page.replace("The encoder", "The diagnostic encoder"),
                &subject
            )
            .is_empty()
        );
        assert!(
            ranges(
                &format!("{page} This applies only during diagnostic export."),
                &subject
            )
            .is_empty()
        );
        assert!(
            ranges(
                &page.replace("The encoder", "The baseline reader"),
                &subject
            )
            .is_empty()
        );
        assert!(
            ranges(
                &page.replace("takes the images", "takes the assistant instructions"),
                &subject
            )
            .is_empty()
        );
        assert!(matches_anchor(
            "Our image story is generated from images in a sequence.",
            quote,
            &subject
        ));
        assert!(!matches_anchor(
            "We generate an image story. The first stage also has images.",
            quote,
            &subject
        ));
        assert!(!matches_anchor(
            "The image story comes from a caption file, and we store images for billing.",
            quote,
            &subject
        ));
        assert!(!matches_anchor(
            "We will generate an image story from images.",
            quote,
            &subject
        ));
        assert!(!matches_anchor(
            "We generate no image stories from images.",
            quote,
            &subject
        ));
        assert!(
            ranges(
                &format!("{page} Our actual encoder never uses this ordering."),
                &subject
            )
            .is_empty()
        );
        assert!(topic("How is the order of the story represented in diagnostic mode?").is_none());
    }
}
