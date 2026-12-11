//! Locate evaluation criteria and their reference comparison in original prose.

pub(crate) fn subject(question: &str) -> Option<Vec<String>> {
    let question = question.trim().to_ascii_lowercase();
    let question = question.strip_suffix('?').unwrap_or(&question);
    let mut words = question.split_whitespace();
    if words.next() != Some("how")
        || !matches!(words.next(), Some("is" | "are" | "was" | "were"))
        || words.next_back() != Some("evaluated")
    {
        return None;
    }
    let subject = words
        .filter(|word| {
            !matches!(
                *word,
                "the"
                    | "a"
                    | "an"
                    | "evaluation"
                    | "performance"
                    | "quality"
                    | "it"
                    | "this"
                    | "that"
                    | "of"
                    | "in"
            )
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    (!subject.is_empty()
        && subject
            .iter()
            .all(|word| word.chars().all(|ch| ch.is_alphanumeric() || ch == '-')))
    .then_some(subject)
}

pub(crate) fn has_criterion(text: &str) -> bool {
    criterion_range_start(&text.to_ascii_lowercase())
        .next()
        .is_some()
}

fn criterion_range_start(lowercase: &str) -> impl Iterator<Item = usize> + '_ {
    [
        "the evaluation is based on ",
        "the evaluation was based on ",
        "the assessment is based on ",
        "the assessment was based on ",
    ]
    .into_iter()
    .flat_map(|phrase| lowercase.match_indices(phrase))
    .map(|(start, _)| start)
    .filter(|start| {
        let prior = &lowercase[..*start];
        prior.trim_end().is_empty() || prior.trim_end().ends_with('.') || prior.ends_with("\n\n")
    })
}

pub(crate) fn proof<'a>(text: &'a str, subject: &[String]) -> Option<&'a str> {
    let lowercase = text.to_ascii_lowercase();
    let mut matches = criterion_range_start(&lowercase).filter_map(|start| {
        let tail = &text[start..];
        let sentences = crate::enumeration::sentences(tail);
        let [criterion, comparison, ..] = sentences.as_slice() else {
            return None;
        };
        let checked = tail[comparison.clone()]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if criterion.start != 0
            || !(checked.starts_with("in this way we compare ")
                || checked.starts_with("we compare "))
            || !checked
                .split_whitespace()
                .any(|word| matches!(word, "with" | "against"))
            || tail[criterion.end..comparison.start].contains("\n\n")
            || !(40..=600).contains(&comparison.end)
        {
            return None;
        }
        let quoted = &tail[..comparison.end];
        let terms = quoted
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>();
        if terms.iter().any(|word| {
            matches!(
                word.as_str(),
                "not" | "never" | "could" | "might" | "would" | "plan" | "planned"
            )
        }) || !subject.iter().all(|word| terms.contains(word))
        {
            return None;
        }
        Some(quoted)
    });
    let candidate = matches.next()?;
    matches.next().is_none().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_the_actual_criterion_and_literal_reference_comparison() {
        let question = "How is segmentation quality evaluated?";
        let topic = subject(question).unwrap();
        let quote = "The evaluation is based on agreement at a boundary. In this way we compare\nreference segmentation with predicted segmentation.";
        let passage = format!("Context.\n{quote}\nA different story follows.");
        assert_eq!(proof(&passage, &topic), Some(quote));
        assert!(
            proof(
                &passage.replace("reference segmentation with", "reference segmentation near"),
                &topic
            )
            .is_none()
        );
        assert!(subject("How is evaluation performed?").is_none());
        assert!(subject("How is it evaluated?").is_none());
        assert!(proof(&passage.replace("is based", "could be based"), &topic).is_none());
    }
}
