//! Original prose that compares the same two alternatives under distinct scopes.

use std::ops::Range;

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '-'))
        .filter(|word| !word.is_empty())
}

pub(crate) struct Request {
    pub pair: [String; 2],
    scope: Vec<String>,
    version: Option<[String; 2]>,
}

impl Request {
    pub(crate) fn parse(question: &str) -> Option<Self> {
        let question = question.to_ascii_lowercase();
        let words = tokens(&question).collect::<Vec<_>>();
        let (left, right, mut scope) = match words.as_slice() {
            ["compare", left, "and", right, ..]
            | ["how", "do", left, "and", right, "compare", ..]
            | ["does", left, "beat" | "outperform", right, ..] => (*left, *right, Vec::new()),
            [
                "on",
                "top",
                "of",
                base,
                "does",
                "the",
                left,
                "layer",
                "work",
                "better",
                "or",
                "the",
                right,
                "layer",
            ] => (*left, *right, vec![(*base).to_owned()]),
            [
                "which",
                "works",
                "better",
                "the",
                left,
                "layer",
                "or",
                "the",
                right,
                "layer",
            ] => (*left, *right, Vec::new()),
            _ => return None,
        };
        let mut versions = words.windows(2).enumerate().filter(|(_, part)| {
            matches!(part[0], "revision" | "release" | "version")
                && part[1].bytes().all(|byte| byte.is_ascii_digit())
        });
        let version = if let Some((at, version)) = versions.next() {
            if versions.next().is_some() {
                return None;
            }
            if let Some(name) = at.checked_sub(1).and_then(|at| words.get(at))
                && !matches!(*name, "the" | "in" | "on" | "under" | "its" | "for")
            {
                scope.push((*name).to_owned());
            }
            Some([version[0].to_owned(), version[1].to_owned()])
        } else {
            None
        };
        (left != right && [left, right].iter().all(|name| name.len() >= 2)).then(|| Self {
            pair: [left.to_owned(), right.to_owned()],
            scope,
            version,
        })
    }

    pub(crate) fn scope_matches(&self, first_page: &str, binding: Option<&str>) -> bool {
        if self.scope.is_empty() && self.version.is_none() {
            return true;
        }
        let title = &first_page[..first_page.floor_char_boundary(320)];
        let head = binding.unwrap_or(title).to_ascii_lowercase();
        let words = tokens(&head).collect::<Vec<_>>();
        self.scope.iter().all(|term| words.contains(&term.as_str()))
            && self.version.as_ref().is_none_or(|version| {
                words
                    .windows(2)
                    .any(|words| words == [version[0].as_str(), version[1].as_str()])
            })
    }
}

pub(crate) struct Alias {
    pub pair: [String; 2],
    pub range: Range<usize>,
}

pub(crate) fn alias(page: &str, request: &Request) -> Option<Alias> {
    let lowercase = page.to_ascii_lowercase();
    let mut bindings = crate::enumeration::sentences(page)
        .into_iter()
        .filter(|range| range.len() <= 180)
        .filter_map(|range| {
            let text = lowercase[range.clone()].trim();
            let name = [
                "we call these techniques",
                "we call these models",
                "we denote these models",
            ]
            .into_iter()
            .find_map(|marker| text.strip_prefix(marker))?;
            let (left, right) = name.split_once(" and ")?;
            let definition = |phrase: &str| {
                let (description, label) = phrase.trim().split_once('(')?;
                let name = label.trim_end_matches('.').strip_suffix(')')?;
                (!name.contains(char::is_whitespace)
                    && name.len() >= 2
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'))
                .then(|| {
                    (
                        tokens(description).map(str::to_owned).collect::<Vec<_>>(),
                        name.to_owned(),
                    )
                })
            };
            let (left_words, left) = definition(left)?;
            let (right_words, right) = definition(right)?;
            let refers = |needle: &str, words: &[String]| {
                words.iter().any(|word| {
                    word == needle
                        || (needle == "rnn" && matches!(word.as_str(), "recurrence" | "recurrent"))
                })
            };
            let pair = if refers(&request.pair[0], &left_words)
                && refers(&request.pair[1], &right_words)
            {
                [left, right]
            } else if refers(&request.pair[0], &right_words)
                && refers(&request.pair[1], &left_words)
            {
                [right, left]
            } else {
                return None;
            };
            (pair[0] != pair[1]).then_some(Alias { pair, range })
        });
    let binding = bindings.next()?;
    bindings.next().is_none().then_some(binding)
}

fn scope_of(sentence: &str, pair: &[String; 2]) -> Option<Vec<String>> {
    let words = tokens(sentence).collect::<Vec<_>>();
    let first = words.iter().position(|word| *word == pair[0])?;
    let second = words.iter().position(|word| *word == pair[1])?;
    let subject_end = first.max(second);
    let middle = &words[first.min(second) + 1..subject_end];
    if middle.is_empty()
        || !middle.iter().any(|word| {
            matches!(
                *word,
                "outperforms" | "beats" | "underperforms" | "better" | "worse" | "higher" | "lower"
            )
        })
    {
        return None;
    }
    if words.iter().any(|word| {
        matches!(
            *word,
            "hypothetical" | "proposed-only" | "previously" | "might" | "would" | "could"
        )
    }) {
        return None;
    }
    let words: Vec<_> = if matches!(words.first().copied(), Some("on" | "in")) {
        tokens(sentence.split_once(',')?.0).skip(1).collect()
    } else {
        let tail = &words[subject_end + 1..];
        let begins = tail
            .iter()
            .position(|word| matches!(*word, "on" | "in" | "for"))?;
        tail[begins + 1..]
            .iter()
            .copied()
            .take_while(|word| !matches!(*word, "by" | "but" | "where" | "with" | "under" | "when"))
            .collect()
    };
    let terms = words
        .into_iter()
        .filter(|term| {
            !matches!(
                *term,
                "a" | "the" | "and" | "dataset" | "datasets" | "mode" | "score" | "set"
            )
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    (!terms.is_empty()).then_some(terms)
}

pub(crate) fn results(page: &str, pair: &[String; 2]) -> Vec<Range<usize>> {
    let lower = page.to_ascii_lowercase();
    let sentences = crate::enumeration::sentences(page);
    let clauses = sentences
        .iter()
        .map(|span| scope_of(&lower[span.clone()], pair))
        .collect::<Vec<_>>();
    let mut results = Vec::new();
    for (at, scopes) in clauses.windows(2).enumerate() {
        let [Some(first), Some(second)] = scopes else {
            continue;
        };
        if first.iter().any(|word| second.contains(word)) {
            continue;
        }
        let beginning = &sentences[at];
        let end = &sentences[at + 1];
        if page[beginning.end..end.start].contains("\n\n") {
            continue;
        }
        let setup = sentences[at.saturating_sub(2)..at]
            .iter()
            .rev()
            .find(|span| {
                let setup = tokens(&lower[(*span).clone()]).collect::<Vec<_>>();
                setup.first() == Some(&"table")
                    && setup.contains(&"results")
                    && setup.contains(&"using")
                    && !page[span.end..beginning.start].contains("\n\n")
                    && end.end - span.start <= 600
            });
        let range = setup.map_or(beginning.start, |span| span.start)..end.end;
        if range.len() > 600 {
            continue;
        }
        results.push(range);
        if results.len() == 2 {
            break;
        }
    }
    results
}

pub(crate) fn asks_for_single_winner(question: &str) -> bool {
    let lowercase = question.to_ascii_lowercase();
    let words = tokens(&lowercase).collect::<Vec<_>>();
    words.starts_with(&["which", "single"])
        && words
            .iter()
            .any(|word| matches!(*word, "wins" | "better" | "higher" | "winner"))
        && !words
            .iter()
            .any(|word| matches!(*word, "release" | "revision" | "version"))
}

pub(crate) fn labeled_version(text: &str) -> Option<(String, String, u32)> {
    let title = text.lines().next()?.to_ascii_lowercase();
    let words = tokens(&title).collect::<Vec<_>>();
    let version = words
        .iter()
        .position(|word| matches!(*word, "revision" | "version" | "release"))?;
    let topic = words.get(..version)?;
    let [name @ .., marker] = topic else {
        return None;
    };
    if name.is_empty() || !matches!(*marker, "benchmark" | "protocol" | "report" | "study") {
        return None;
    }
    let amount = words.get(version + 1)?.parse::<u32>().ok()?;
    Some((topic.join(" "), words[version].to_owned(), amount))
}

pub(crate) fn missing_single_overall<'a>(
    question: &str,
    claims: impl Iterator<Item = &'a str>,
) -> bool {
    let question = question.to_ascii_lowercase();
    let words = tokens(&question).collect::<Vec<_>>();
    if !words.starts_with(&["which", "single"]) || !words.contains(&"overall") {
        return false;
    }
    let mut shows_exception = false;
    for quote in claims {
        let quote = quote.to_ascii_lowercase();
        let words = tokens(&quote).collect::<Vec<_>>();
        if words
            .iter()
            .any(|word| matches!(*word, "overall" | "aggregate" | "average" | "combined"))
        {
            return false;
        }
        shows_exception |= words.contains(&"except")
            && words
                .iter()
                .filter(|term| matches!(**term, "wins" | "beats" | "outperforms"))
                .count()
                >= 2;
    }
    shows_exception
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_scope_and_actual_reported_exception() {
        let q = Request::parse("Compare Aster and Birch in Cedar revision 2.").unwrap();
        assert!(q.scope_matches("Cedar benchmark, revision 2", None));
        assert!(!q.scope_matches("Pine benchmark, revision 2", None));
        let p = "Aster beats Birch on recall and precision. On calibration error, Birch performs better than Aster.";
        assert_eq!(
            &results(p, &q.pair)[..],
            std::slice::from_ref(&(0..p.len()))
        );
        assert!(results(&p.replace("calibration error", "recall"), &q.pair).is_empty());
        assert!(results(&p.replace("On calibration", "\n\nOn calibration"), &q.pair).is_empty());
        assert!(missing_single_overall(
            "Which single model is better overall in Cedar revision 2?",
            ["Aster wins the first two metrics, except calibration error, where Birch wins."]
                .into_iter(),
        ));
    }

    #[test]
    fn binds_both_parenthetical_alternatives() {
        let q = Request::parse(
            "On top of BERT does the RNN layer work better or the transformer layer?",
        )
        .unwrap();
        let page = "We call these techniques Recurrence over BERT (Red) and Transformer over\nBERT (Blue).";
        let definition = alias(page, &q).unwrap();
        assert_eq!(definition.pair, ["red", "blue"]);
        assert_eq!(&page[definition.range], page);
        assert!(alias(&page.replace("Transformer", "LSTM"), &q).is_none());
    }
}
