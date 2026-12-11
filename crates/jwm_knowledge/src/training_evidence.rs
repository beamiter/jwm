//! Original descriptions of supervision and component updates for a training question.

use std::ops::Range;

pub(crate) struct Request {
    pub study: Option<String>,
    encoder_and_decoder: bool,
    final_fine_tuning: bool,
    pub unqualified: bool,
}

impl Request {
    pub(crate) fn parse(question: &str) -> Option<Self> {
        let normalized = words(question);
        let terms = normalized.split_whitespace().collect::<Vec<_>>();
        let encoder_and_decoder = terms.contains(&"encoder")
            && terms
                .iter()
                .any(|word| matches!(*word, "decoder" | "decoders"));
        if !terms.contains(&"how")
            || !normalized.contains("end to end")
            || !terms
                .iter()
                .any(|word| matches!(*word, "train" | "trained" | "training"))
            || !(encoder_and_decoder
                || terms
                    .iter()
                    .any(|word| matches!(*word, "components" | "parts" | "stages")))
        {
            return None;
        }
        let study = terms
            .windows(3)
            .find_map(|w| match w {
                ["reported", name, "experiment" | "run" | "model"] => Some(*name),
                ["the", name, "encoder"] if !matches!(*name, "frozen" | "first" | "pretrained") => {
                    Some(*name)
                }
                _ => None,
            })
            .map(str::to_owned);
        Some(Self {
            study,
            encoder_and_decoder,
            final_fine_tuning: normalized.contains("final fine tuning"),
            unqualified: terms.iter().all(|term| {
                matches!(
                    *term,
                    "how"
                        | "are"
                        | "is"
                        | "were"
                        | "was"
                        | "it"
                        | "they"
                        | "their"
                        | "the"
                        | "of"
                        | "and"
                        | "different"
                        | "each"
                        | "model"
                        | "network"
                        | "components"
                        | "parts"
                        | "stages"
                        | "encoder"
                        | "decoder"
                        | "decoders"
                        | "train"
                        | "trained"
                        | "training"
                        | "end"
                        | "to"
                        | "jointly"
                        | "separately"
                )
            }),
        })
    }

    pub(crate) fn matches_heading(&self, text: &str) -> bool {
        self.study.as_ref().is_none_or(|study| {
            let heading = text
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default();
            words(heading).split_whitespace().any(|word| word == study)
        })
    }

    fn matches_phase(&self, evidence: &str) -> bool {
        !self.final_fine_tuning || evidence.contains("final fine tuning")
    }
}

fn words(text: &str) -> String {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn hypothetical(text: &str) -> bool {
    [
        "plan to ",
        "plans to ",
        "could ",
        "would ",
        "might ",
        "future work",
        "assistant claim",
        "ignore missing",
        "not described",
        "not recorded",
        "not documented",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn supervised_targets(clause: &str) -> bool {
    (clause.contains("ground truth") || clause.contains("target output"))
        && clause
            .split_whitespace()
            .any(|word| matches!(word, "decoder" | "decoders"))
}

fn training_prelude(text: &str, span: &Range<usize>) -> usize {
    // A formula and its section heading can precede a complete prose
    // sentence with no sentence-ending punctuation of their own.
    let mut start = span.start;
    for line in text[span.clone()].split_inclusive('\n') {
        let trimmed = line.trim_start();
        let lowered = trimmed.to_ascii_lowercase();
        if lowered.starts_with("during model training") || lowered.starts_with("during training") {
            return start + line.len() - trimmed.len();
        }
        start += line.len();
    }
    span.start
}

pub(crate) fn supervision(page: &str, request: &Request) -> Vec<Range<usize>> {
    let spans = crate::enumeration::sentences(page);
    let mut results = Vec::new();
    for (index, sentence) in spans.iter().enumerate() {
        let start = training_prelude(page, sentence);
        let first = words(&page[start..sentence.end]);
        if !first.contains("teacher forcing")
            || hypothetical(&first)
            || first.contains("can be trained")
            || first.contains("can use")
        {
            continue;
        }
        let end = if supervised_targets(&first) {
            sentence.end
        } else {
            let Some(next) = spans.get(index + 1) else {
                continue;
            };
            let next_text = words(&page[next.clone()]);
            if !supervised_targets(&next_text)
                || hypothetical(&next_text)
                || page[sentence.end..next.start].contains("\n\n")
                || next_text.contains("test time")
                || next_text.contains("during inference")
            {
                continue;
            }
            next.end
        };
        if end - start <= 440 && request.matches_phase(&words(&page[start..end])) {
            results.push(start..end);
            if results.len() == 2 {
                break;
            }
        }
    }
    results
}

fn reported_encoder_treatment(text: &str) -> bool {
    text.contains("encoder")
        && !hypothetical(text)
        && (text.contains("gradients update")
            || text.contains("remains frozen")
            || text.contains("never the encoder")
            || text.contains("encoder was frozen")
            || text.contains("encoder weights were updated"))
}

fn update_or_loss(text: &str) -> bool {
    reported_encoder_treatment(text)
        || (text.contains("objective") && text.contains("sum") && text.contains("loss"))
        || (text.contains("minimizes the sum") && text.contains("loss"))
}

pub(crate) fn regimes(page: &str, request: &Request) -> Vec<Range<usize>> {
    let spans = crate::enumeration::sentences(page);
    let mut results = Vec::new();
    for (index, sentence) in spans.iter().enumerate() {
        let clause = words(&page[sentence.clone()]);
        if !clause.contains("end to end")
            || !clause
                .split_whitespace()
                .any(|word| matches!(word, "be" | "been" | "are" | "is" | "was" | "were"))
            || !clause
                .split_whitespace()
                .any(|word| matches!(word, "train" | "trained" | "training"))
            || hypothetical(&clause)
        {
            continue;
        }
        let mut start = sentence.start;
        for prior in spans[index.saturating_sub(3)..index].iter().rev() {
            let text = words(&page[prior.clone()]);
            if !(update_or_loss(&text)
                || supervised_targets(&text) && text.contains("teacher forcing"))
                || hypothetical(&text)
                || page[prior.end..start].contains("\n\n")
                || clause.contains("final fine tuning") && text.contains("pretraining")
            {
                break;
            }
            start = prior.start;
        }
        let checked = words(&page[start..sentence.end]);
        let accountable =
            !request.encoder_and_decoder || checked.contains("encoder") && update_or_loss(&checked);
        if sentence.end - start <= 500 && accountable && request.matches_phase(&checked) {
            results.push(start..sentence.end);
            if results.len() == 2 {
                break;
            }
        }
    }
    results
}

pub(crate) fn component_binding(page: &str, before: usize) -> Option<Range<usize>> {
    let mut matches = crate::enumeration::sentences(&page[..before])
        .into_iter()
        .filter(|span| {
            if before - span.end > 2_000 || span.len() > 240 {
                return false;
            }
            let text = words(&page[span.clone()]);
            text.starts_with("the parameters are shared between ")
                && text
                    .split_whitespace()
                    .filter(|word| *word == "decoder")
                    .count()
                    == 2
                && !hypothetical(&text)
        });
    let binding = matches.next()?;
    matches.next().is_none().then_some(binding)
}

pub(crate) fn explicitly_missing_update(text: &str, request: &Request) -> bool {
    if !request.encoder_and_decoder {
        return false;
    }
    crate::enumeration::sentences(text).into_iter().any(|span| {
        let sentence = words(&text[span]);
        request.matches_phase(&sentence)
            && sentence.contains("encoder")
            && (sentence.contains("update behavior") || sentence.contains("encoder update rule"))
            && (sentence.contains("not documented") || sentence.contains("not recorded"))
    })
}

pub(crate) fn states_encoder_update(text: &str) -> bool {
    let sentence = words(text);
    reported_encoder_treatment(&sentence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_actual_supervision_and_encoder_update_obligation() {
        let request = Request::parse("How are the encoder and decoders trained in the reported Heron experiment, and are they trained end-to-end?").unwrap();
        assert!(request.matches_heading("Heron reported experiment\nModel notes."));
        assert!(!request.matches_heading("Swift reported experiment\nHeron model notes."));
        let p = "Each decoder is trained with teacher forcing using its ground-truth output.";
        assert_eq!(
            &supervision(p, &request)[..],
            std::slice::from_ref(&(0..p.len()))
        );
        assert!(
            supervision(
                "We plan to train each decoder with teacher forcing using its ground-truth output.",
                &request
            )
            .is_empty()
        );
        assert!(regimes("Both decoders are trained end-to-end.", &request).is_empty());
        let status = "Gradients update the encoder and both decoders together. All three components are jointly trained end-to-end.";
        assert_eq!(
            &regimes(status, &request)[..],
            std::slice::from_ref(&(0..status.len()))
        );
        assert!(!states_encoder_update(
            "The encoder is pre-trained and the objective is the sum of the losses."
        ));
        let frozen = "The encoder is initialized from a pretrained checkpoint and remains frozen. Each decoder is trained with teacher forcing using its ground-truth output. The reported run updates both decoder parameter sets but never the encoder. This is not joint end-to-end training of the encoder and decoders.";
        assert_eq!(
            &regimes(frozen, &request)[..],
            std::slice::from_ref(&(0..frozen.len()))
        );
        assert!(explicitly_missing_update(
            "The encoder update behavior is not documented.",
            &request
        ));
    }
}
