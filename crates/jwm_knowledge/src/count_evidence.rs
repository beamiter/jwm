//! Exact count relations shared by PDF ranking and extractive answer candidates.

use std::ops::Range;

const MAX_CLAUSE_BYTES: usize = 600;
const MAX_SOURCE_BYTES: usize = 4_800;
const MAX_SOURCES: usize = 6;

pub(crate) struct CountClause<'a> {
    pub source: u32,
    pub quote: &'a str,
    pub range_in_passage: Range<usize>,
}

struct CountMatch {
    range: Range<usize>,
    count_range: Range<usize>,
    ambiguous: bool,
}

struct CountWord<'a> {
    text: &'a str,
    range: Range<usize>,
}

fn numeric_joiner(ch: char) -> bool {
    matches!(
        ch,
        '-' | '+' | '−' | '–' | '—' | ':' | '/' | '%' | '‰' | '％'
    )
}

fn count_words(text: &str) -> Vec<CountWord<'_>> {
    let mut words = Vec::new();
    let mut first = None;
    for (at, ch) in text.char_indices() {
        if ch.is_alphanumeric() || matches!(ch, ',' | '.' | ';' | '?' | '!') || numeric_joiner(ch) {
            first.get_or_insert(at);
        } else if let Some(start) = first.take() {
            words.push(CountWord {
                text: &text[start..at],
                range: start..at,
            });
        }
    }
    if let Some(start) = first {
        words.push(CountWord {
            text: &text[start..],
            range: start..text.len(),
        });
    }
    words
}

pub(crate) struct CountTarget {
    noun: String,
    split: Option<&'static str>,
    human_participants: bool,
}

impl CountTarget {
    pub(crate) fn parse(question: &str) -> Option<Self> {
        let folded = question.to_ascii_lowercase();
        let mut words = folded
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .filter(|word| !word.is_empty());
        if words.next()? != "how" || words.next()? != "many" {
            return None;
        }
        let first = words.next()?;
        let head = if matches!(first, "different" | "distinct") {
            words.next()?
        } else {
            first
        };
        let split = dataset_split(head);
        let noun = singular(if split.is_some() { words.next()? } else { head }).to_owned();
        let human_participants = split.is_none()
            && matches!(
                noun.as_str(),
                "participant" | "person" | "people" | "volunteer" | "respondent"
            );
        Some(Self {
            noun,
            split,
            human_participants,
        })
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        self.visit_matches(text, |_| true)
    }

    fn visit_matches(&self, text: &str, mut found: impl FnMut(CountMatch) -> bool) -> bool {
        let folded = text.to_ascii_lowercase();
        let words = count_words(&folded);
        let width = 2 + usize::from(self.split.is_some());
        for (at, tokens) in words.windows(width).enumerate() {
            let noun = singular(
                tokens[width - 1]
                    .text
                    .trim_end_matches([',', '.', ';', ':', '?', '!']),
            );
            let exact = noun == self.noun
                && self
                    .split
                    .is_none_or(|split| dataset_split(tokens[1].text) == Some(split));
            let recruited = self.human_participants
                && matches!(
                    noun,
                    "crowdworker" | "worker" | "participant" | "volunteer" | "respondent"
                )
                && words[at.saturating_sub(4)..at]
                    .iter()
                    .any(|word| matches!(word.text, "recruited" | "recruit" | "recruiting"));
            let joined_numeric = at > 0 && words[at - 1].text.chars().all(numeric_joiner);
            if !(exact || recruited) || joined_numeric || !count_literal(tokens[0].text) {
                continue;
            }
            let compound = at > 0 && count_literal(words[at - 1].text);
            let alternative = at > 1
                && matches!(words[at - 1].text, "or" | "to")
                && count_literal(words[at - 2].text);
            if found(CountMatch {
                range: tokens[0].range.start..tokens[width - 1].range.end,
                count_range: tokens[0].range.clone(),
                ambiguous: compound || alternative,
            }) {
                return true;
            }
        }
        false
    }
}

/// Detect a narrow contradiction between otherwise identical, explicitly
/// named affirmative count statements. Other differences remain unresolved.
pub(crate) fn has_named_count_conflict<'a>(
    question: &str,
    quotes: impl IntoIterator<Item = &'a str>,
) -> bool {
    let Some(target) = CountTarget::parse(question) else {
        return false;
    };
    let mut seen = Vec::<(String, String)>::new();
    for quote in quotes {
        let Some((template, value)) = named_count_template(&target, quote.trim()) else {
            continue;
        };
        if seen
            .iter()
            .any(|(old, count)| *old == template && *count != value)
        {
            return true;
        }
        seen.push((template, value));
    }
    false
}

/// Recognize a narrow absence of count evidence. A quantity or an inferable
/// enumeration keeps the answer for semantic review, even if its scope may
/// still be wrong.
pub(crate) fn is_missing_count_answer<'a>(
    question: &str,
    quotations: impl IntoIterator<Item = &'a str>,
) -> bool {
    if CountTarget::parse(question).is_none() {
        return false;
    }
    let mut observed = false;
    for quote in quotations {
        let quote = quote.trim();
        if quote.is_empty() {
            return false;
        }
        observed = true;
        if has_quantity_signal(quote) || may_enumerate_items(quote) {
            return false;
        }
    }
    observed
}

fn has_quantity_signal(text: &str) -> bool {
    if text.chars().any(|ch| {
        ch.is_numeric()
            || "零〇一二三四五六七八九十百千万亿两壹贰叁肆伍陆柒捌玖拾佰仟萬億∞".contains(ch)
    }) {
        return true;
    }
    let folded = text.to_ascii_lowercase();
    folded.split(|ch: char| !ch.is_alphabetic()).any(|word| {
        !word.is_empty()
            && (count_literal(word)
                || [
                    "a",
                    "an",
                    "both",
                    "either",
                    "neither",
                    "none",
                    "no",
                    "nil",
                    "all",
                    "any",
                    "each",
                    "every",
                    "some",
                    "several",
                    "many",
                    "few",
                    "fewer",
                    "more",
                    "most",
                    "less",
                    "multiple",
                    "numerous",
                    "couple",
                    "couples",
                    "pair",
                    "pairs",
                    "dozen",
                    "dozens",
                    "score",
                    "scores",
                    "hundreds",
                    "thousands",
                    "millions",
                    "billions",
                    "billion",
                    "trillion",
                    "single",
                    "double",
                    "triple",
                    "once",
                    "twice",
                    "thrice",
                    "half",
                    "quarter",
                    "third",
                    "fourth",
                    "fifth",
                    "first",
                    "second",
                    "binary",
                    "ternary",
                    "boolean",
                    "infinite",
                    "unlimited",
                    "n",
                    "m",
                    "k",
                ]
                .contains(&word))
    }) || text.split_whitespace().any(|word| {
        let token = word.trim_matches(|ch: char| !ch.is_alphabetic());
        !token.is_empty()
            && token.len() <= 12
            && token
                .chars()
                .all(|ch| matches!(ch, 'I' | 'V' | 'X' | 'L' | 'C' | 'D' | 'M'))
    })
}

fn may_enumerate_items(text: &str) -> bool {
    // Lists need not contain a written cardinal: names and labels can be the
    // complete extractive evidence for a count.
    if text
        .chars()
        .any(|ch| matches!(ch, ',' | ';' | ':' | '/' | '、' | '，' | '；'))
        || text
            .lines()
            .any(|line| line.trim_start().starts_with(['-', '*', '•', '●']))
    {
        return true;
    }
    let folded = text.to_ascii_lowercase();
    if folded
        .split(|ch: char| !ch.is_alphabetic())
        .any(|word| matches!(word, "and" | "or"))
    {
        return true;
    }
    let labels = text
        .split_whitespace()
        .map(|word| word.trim_matches(|ch: char| !ch.is_alphabetic()))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    !labels.is_empty()
        && labels.iter().all(|word| {
            word.chars().all(char::is_alphabetic)
                && word.chars().next().is_some_and(char::is_uppercase)
        })
}

/// Veto a candidate when an original passage contains the same named count
/// statement, with an identical predicate, but a different integer value.
pub(crate) fn contradicts_named_count<'a>(
    question: &str,
    candidate: &str,
    passages: impl IntoIterator<Item = &'a str>,
) -> bool {
    let Some(target) = CountTarget::parse(question) else {
        return false;
    };
    let candidates = named_counts_in_text(&target, candidate);
    let [(template, value)] = candidates.as_slice() else {
        return false;
    };
    passages.into_iter().any(|text| {
        named_counts_in_text(&target, text)
            .iter()
            .any(|(other, count)| other == template && count != value)
    })
}

fn named_counts_in_text(target: &CountTarget, text: &str) -> Vec<(String, String)> {
    let mut result = Vec::new();
    target.visit_matches(text, |found| {
        if found.ambiguous {
            return false;
        }
        let Some(range) = complete_clause(text, found.range.clone()) else {
            return false;
        };
        let clause = &text[range];
        for start in
            std::iter::once(0).chain(clause.match_indices(char::from(10)).map(|(at, _)| at + 1))
        {
            if !heading_prefix(&clause[..start]) {
                continue;
            }
            if let Some(named) = named_count_template(target, clause[start..].trim()) {
                result.push(named);
                break;
            }
        }
        false
    });
    result.sort_unstable();
    result.dedup();
    result
}

fn heading_prefix(prefix: &str) -> bool {
    prefix.lines().all(|line| {
        let line = line.trim();
        if line.is_empty() {
            return true;
        }
        let words = line.split_whitespace().collect::<Vec<_>>();
        line.len() <= 80
            && words.len() <= 10
            && line
                .chars()
                .all(|ch| ch.is_alphanumeric() || ch.is_whitespace() || ch == '-')
            && !words.iter().any(|word| {
                [
                    "not",
                    "no",
                    "never",
                    "neither",
                    "nor",
                    "without",
                    "false",
                    "incorrect",
                    "invalid",
                    "rejected",
                    "denied",
                    "hypothetical",
                    "if",
                    "unless",
                    "could",
                    "might",
                    "may",
                    "would",
                    "should",
                    "can",
                    "cannot",
                    "must",
                    "we",
                    "it",
                    "they",
                    "that",
                    "is",
                    "are",
                    "was",
                    "were",
                    "do",
                    "does",
                    "did",
                    "has",
                    "have",
                    "had",
                ]
                .iter()
                .any(|blocked| word.eq_ignore_ascii_case(blocked))
            })
    })
}

fn named_count_template(target: &CountTarget, quote: &str) -> Option<(String, String)> {
    if quote.len() > MAX_CLAUSE_BYTES || !quote.ends_with('.') {
        return None;
    }
    let mut relation = None;
    let mut ambiguous = false;
    target.visit_matches(quote, |found| {
        if found.ambiguous || relation.is_some() {
            ambiguous = true;
            return true;
        }
        relation = Some(found);
        false
    });
    let relation = relation?;
    if ambiguous || complete_clause(quote, relation.range.clone())? != (0..quote.len()) {
        return None;
    }
    let words = count_words(quote);
    let count_at = words
        .iter()
        .position(|word| word.range == relation.count_range)?;
    let scope_at = match count_at {
        4 => 2,
        5 if words[2].text.eq_ignore_ascii_case("user") => 3,
        _ => return None,
    };
    let name = words.get(1)?.text;
    if !words[0].text.eq_ignore_ascii_case("the")
        || !name.chars().next()?.is_uppercase()
        || !name.chars().all(char::is_alphabetic)
        || !name.chars().any(char::is_lowercase)
        || [
            "study",
            "trial",
            "experiment",
            "survey",
            "dataset",
            "corpus",
            "user",
            "control",
            "training",
            "testing",
            "validation",
            "development",
            "first",
            "second",
            "main",
            "primary",
            "secondary",
            "current",
            "previous",
            "new",
            "original",
            "final",
            "anonymous",
            "unnamed",
        ]
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
        || ![
            "study",
            "trial",
            "experiment",
            "survey",
            "dataset",
            "corpus",
            "cohort",
        ]
        .iter()
        .any(|word| words[scope_at].text.eq_ignore_ascii_case(word))
        || ![
            "recruited",
            "enrolled",
            "included",
            "contained",
            "contains",
            "has",
            "had",
        ]
        .iter()
        .any(|word| words[count_at - 1].text.eq_ignore_ascii_case(word))
        || count_at + 2 + usize::from(target.split.is_some()) != words.len()
    {
        return None;
    }
    let count = &quote[relation.count_range];
    if !count
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b',')
    {
        return None;
    }
    let digits = count.replace(',', "");
    let value = digits.trim_start_matches('0');
    let value = if value.is_empty() { "0" } else { value }.to_owned();
    let template = words
        .iter()
        .enumerate()
        .map(|(at, word)| {
            if at == count_at {
                "#".to_owned()
            } else {
                word.text.to_ascii_lowercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    Some((template, value))
}

fn dataset_split(word: &str) -> Option<&'static str> {
    match word {
        "train" | "training" => Some("train"),
        "test" | "testing" => Some("test"),
        "development" => Some("development"),
        "validation" => Some("validation"),
        _ => None,
    }
}

fn singular(word: &str) -> &str {
    word.strip_suffix('s').unwrap_or(word)
}

fn count_literal(word: &str) -> bool {
    if matches!(
        word,
        "zero"
            | "one"
            | "two"
            | "three"
            | "four"
            | "five"
            | "six"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
            | "eleven"
            | "twelve"
            | "thirteen"
            | "fourteen"
            | "fifteen"
            | "sixteen"
            | "seventeen"
            | "eighteen"
            | "nineteen"
            | "twenty"
            | "thirty"
            | "forty"
            | "fifty"
            | "sixty"
            | "seventy"
            | "eighty"
            | "ninety"
            | "hundred"
            | "thousand"
            | "million"
    ) {
        return true;
    }
    let mut groups = word.split(',');
    let first = groups.next().unwrap_or_default();
    !first.is_empty()
        && first.bytes().all(|byte| byte.is_ascii_digit())
        && (!word.contains(',') || first.len() <= 3)
        && groups.all(|group| group.len() == 3 && group.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Find one complete, uniquely located source clause with a count relation.
/// Multiple matching clauses, quantities, or source ordinals remain unresolved.
pub(crate) fn find_count_clause<'a>(
    question: &str,
    passages: impl IntoIterator<Item = (u32, &'a str)>,
) -> Option<CountClause<'a>> {
    let target = CountTarget::parse(question)?;
    let mut sources = Vec::new();
    let mut bytes = 0usize;
    let mut candidate = None;
    for (source, text) in passages {
        if !(1..=MAX_SOURCES as u32).contains(&source)
            || sources.len() == MAX_SOURCES
            || sources.contains(&source)
            || text.trim().is_empty()
        {
            return None;
        }
        sources.push(source);
        bytes = bytes.checked_add(text.len())?;
        if bytes > MAX_SOURCE_BYTES {
            return None;
        }
        let mut relation = None;
        let mut ambiguous = false;
        target.visit_matches(text, |found| {
            if found.ambiguous || relation.is_some() {
                ambiguous = true;
                return true;
            }
            relation = Some(found.range);
            false
        });
        if ambiguous {
            return None;
        }
        let Some(relation) = relation else {
            continue;
        };
        if candidate.is_some() {
            return None;
        }
        let range = complete_clause(text, relation)?;
        let quote = &text[range.clone()];
        // Recruitment aliases must be supported within the returned clause.
        if !target.matches(quote) || !unique_at(text, quote, range.start) {
            return None;
        }
        candidate = Some(CountClause {
            source,
            quote,
            range_in_passage: range,
        });
    }
    candidate
}

fn unique_at(text: &str, quote: &str, expected: usize) -> bool {
    let Some(first) = text.find(quote) else {
        return false;
    };
    first == expected && !text[text.ceil_char_boundary(first + 1)..].contains(quote)
}

fn complete_clause(text: &str, relation: Range<usize>) -> Option<Range<usize>> {
    let mut start = 0;
    for (at, ch) in text.char_indices() {
        if !matches!(ch, '.' | '?' | '!' | '。' | '？' | '！') {
            continue;
        }
        let after = at + ch.len_utf8();
        if ch == '.'
            && text[..at].chars().next_back().is_some_and(char::is_numeric)
            && text[after..].chars().next().is_some_and(char::is_numeric)
        {
            continue;
        }
        let word = text[..at]
            .rsplit(|ch: char| !ch.is_ascii_alphabetic())
            .next()
            .unwrap_or_default();
        if ch == '.'
            && ["e", "g", "al", "dr", "mr", "ms", "vs", "fig", "no"]
                .iter()
                .any(|abbr| word.eq_ignore_ascii_case(abbr))
        {
            continue;
        }
        let closers = text[after..]
            .chars()
            .take_while(|ch| {
                matches!(
                    *ch as u32,
                    34 | 39 | 0x201d | 0x2019 | 41 | 0xff09 | 93 | 0x3011
                )
            })
            .map(char::len_utf8)
            .sum::<usize>();
        let end = after + closers;
        if !text[end..].chars().next().is_none_or(char::is_whitespace) {
            continue;
        }
        if start <= relation.start && relation.end <= end {
            let raw = &text[start..end];
            let first = start + raw.len() - raw.trim_start().len();
            if end - first > MAX_CLAUSE_BYTES
                || start == 0
                    && !text[first..]
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_uppercase() || ch.is_ascii_digit())
            {
                return None;
            }
            return Some(first..end);
        }
        start = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_answer_absence_does_not_discard_quantifiers_or_enumerated_evidence() {
        let question = "How many participants joined the study?";
        assert!(is_missing_count_answer(
            question,
            ["The Meridian task is symbol matching."],
        ));
        assert!(is_missing_count_answer(
            "How many training samples were used?",
            ["The training material describes symbol matching."],
        ));
        for quote in [
            "The study recruited 24 participants.",
            "The study recruited 24K participants.",
            "The study recruited twenty-four participants.",
            "The study enrolled zero participants.",
            "No participants enrolled.",
            "Both participants completed the study.",
            "Dozens of participants joined.",
            "There were between twelve and twenty participants.",
            "The sample contained 24–26 participants.",
            "There were n participants.",
            "There were IV participants.",
            "三名参与者完成了研究。",
            "The participants were Alice, Bob, and Cara.",
            "The participants were Alice and Bob.",
            "- Alice\n- Bob",
            "English Hindi Others",
            "PER LOC ORG MISC",
            "French",
        ] {
            assert!(!is_missing_count_answer(question, [quote]), "{quote}");
        }
        assert!(!is_missing_count_answer(
            question,
            [
                "The task is symbol matching.",
                "Twenty-four participants joined."
            ],
        ));
        assert!(!is_missing_count_answer(
            "What task did participants perform?",
            ["The Meridian task is symbol matching."],
        ));
        assert!(!is_missing_count_answer(question, std::iter::empty()));
    }

    #[test]
    fn multiline_named_count_passages_veto_only_the_same_study() {
        let question = "How many participants were recruited for this visual sorting exercise?";
        let candidate = "2 User study\nThe Cedar study recruited 37 participants.";
        let main = "2 User study\nThe Cedar study recruited 37 participants.\nEach participant was assigned a visual sorting task.\nThe number of valid completed responses was not recorded.";
        let addendum = "Cedar enrollment addendum\nThis addendum concerns the Cedar visual sorting exercise.\nThe Cedar study recruited 41 participants.\nThis count concerns the same cohort and enrollment measurement.";
        assert!(contradicts_named_count(
            question,
            candidate,
            [main, addendum]
        ));
        assert!(!contradicts_named_count(
            question,
            candidate,
            [
                main,
                "Oak enrollment report\nThe Oak study recruited 58 participants.",
            ]
        ));
        assert!(!contradicts_named_count(
            question,
            candidate,
            ["3 Results\nThe Cedar study recruited 037 participants.",]
        ));
        for passage in [
            "2 User study\nThe Cedar study did not recruit 41 participants.",
            "2 User study\nThe Cedar study recruited about 41 participants.",
            "This statement is false\nThe Cedar study recruited 41 participants.",
            "We hypothesize that\nThe Cedar study recruited 41 participants.",
            "The Cedar study could recruit 41 participants.",
        ] {
            assert!(
                !contradicts_named_count(question, candidate, [passage]),
                "{passage}"
            );
        }
        assert!(contradicts_named_count(
            question,
            "Cedar user study\nThe Cedar study recruited 37 participants.",
            ["4 Enrollment\nThe Cedar study recruited 41 participants."],
        ));
    }

    #[test]
    fn named_count_contradictions_keep_the_same_affirmative_scope() {
        let question = "How many participants did the Meridian user study recruit?";
        let a = "The Meridian user study recruited 24 participants.";
        let b = "The Meridian user study recruited 26 participants.";
        assert!(has_named_count_conflict(question, [a, b]));
        assert!(has_named_count_conflict(question, [a, b, a]));
        assert!(!has_named_count_conflict(
            question,
            [a, "The Horizon user study recruited 26 participants."]
        ));
        assert!(!has_named_count_conflict(
            question,
            [a, "The Meridian user study recruited 024 participants."]
        ));
        assert!(!has_named_count_conflict(
            question,
            [
                "The Meridian user study recruited 1,000 participants.",
                "The Meridian user study recruited 1000 participants.",
            ]
        ));
        assert!(has_named_count_conflict(
            question,
            [
                "The Meridian study enrolled 1,000 participants.",
                "The Meridian study enrolled 1,100 participants.",
            ]
        ));
        for pair in [
            [
                "The user study recruited 24 participants.",
                "The user study recruited 26 participants.",
            ],
            [
                "Study A recruited 24 participants.",
                "Study B recruited 26 participants.",
            ],
            [
                "The alpha study recruited 24 participants.",
                "The alpha study recruited 26 participants.",
            ],
            [
                "The ALPHA study recruited 24 participants.",
                "The ALPHA study recruited 26 participants.",
            ],
            [
                "The Control study recruited 24 participants.",
                "The Control study recruited 26 participants.",
            ],
            [
                "The Meridian study did not recruit 24 participants.",
                "The Meridian study did not recruit 26 participants.",
            ],
            [
                "The Meridian study could recruit 24 participants.",
                "The Meridian study could recruit 26 participants.",
            ],
            [
                "The Meridian study recruited about 24 participants.",
                "The Meridian study recruited about 26 participants.",
            ],
            [
                "The Meridian study recruited 24 participants in English.",
                "The Meridian study recruited 26 participants in Hindi.",
            ],
            [
                "The Meridian study recruited 24–26 participants.",
                "The Meridian study recruited 26–28 participants.",
            ],
        ] {
            assert!(!has_named_count_conflict(question, pair), "{pair:?}");
        }
    }

    #[test]
    fn a_count_clause_keeps_original_unicode_bytes_and_source_ordinal() {
        let quote = "We recruited 100 crowdworkers on AMT and\nmeasured completion times.";
        let text = format!("Résumé of the user study. {quote} Further results follow.");
        let candidate = find_count_clause(
            "How many participants tried the game?",
            [(1, "Unrelated context."), (3, text.as_str())],
        )
        .unwrap();
        assert_eq!(candidate.source, 3);
        assert_eq!(candidate.quote, quote);
        assert_eq!(&text[candidate.range_in_passage], quote);
    }

    #[test]
    fn count_candidates_retain_qualifications_and_dataset_split() {
        let limited = "Study U allowed up to 12 participants; actual enrollment was not recorded.";
        assert_eq!(
            find_count_clause("How many participants enrolled?", [(1, limited)])
                .unwrap()
                .quote,
            limited,
        );
        let source = "The dataset has 280,000 training samples and 12,000 test samples.";
        assert_eq!(
            find_count_clause("How many training samples were used?", [(1, source)])
                .unwrap()
                .quote,
            source,
        );
        assert!(
            find_count_clause("How many validation samples were used?", [(1, source)],).is_none()
        );
        assert_eq!(
            find_count_clause(
                "How many participants enrolled?",
                [(1, "Study Z enrolled zero participants.")]
            )
            .unwrap()
            .quote,
            "Study Z enrolled zero participants.",
        );
    }

    #[test]
    fn conflicting_or_repeated_source_conditions_never_select_a_majority() {
        let question = "How many annotators tagged the text?";
        assert!(
            find_count_clause(
                question,
                [
                    (1, "Study A used three annotators."),
                    (2, "Study A used three annotators."),
                    (3, "Study B used four annotators."),
                ],
            )
            .is_none()
        );
        assert!(find_count_clause(question, [(7, "Study A used three annotators.")],).is_none());
        assert!(
            find_count_clause(
                question,
                [(
                    1,
                    "Study A used three annotators. Study A used three annotators."
                )],
            )
            .is_none()
        );
        assert!(
            find_count_clause(
                question,
                [(
                    1,
                    "The English text used three annotators; the Hindi text used three annotators."
                )],
            )
            .is_none()
        );
        assert!(
            find_count_clause(
                question,
                [(1, "Study A used three annotators."), (1, "Other context.")],
            )
            .is_none()
        );
    }

    #[test]
    fn ratios_ranges_fragments_and_unbound_recruitment_are_not_clauses() {
        let question = "How many annotators tagged the text?";
        for source in [
            "The model used a three word window.",
            "The system retained 100% annotators.",
            "The system retained 100‰ annotators.",
            "It used 100–200 annotators.",
            "It used 100 — 200 annotators.",
            "A ratio of 24/7 annotators was specified.",
            "A ratio of 24 / 7 annotators was specified.",
            "The value was 12 : 30 annotators.",
            "One or two annotators tagged the text.",
            "Three hundred annotators tagged the text.",
            "Three annotators tagged the text",
            "were labeled by three annotators.",
        ] {
            assert!(
                find_count_clause(question, [(1, source)]).is_none(),
                "{source}"
            );
        }
        assert!(
            find_count_clause(
                "How many participants tried the game?",
                [(
                    1,
                    "The study recruited several people. 100 crowdworkers attended."
                )],
            )
            .is_none()
        );
        let long = format!(
            "{} Three annotators tagged the text.",
            "Background ".repeat(60)
        );
        assert!(find_count_clause(question, [(1, long.as_str())]).is_none());
    }

    #[test]
    fn count_relation_requires_the_asked_entity_and_recruited_human_roles() {
        let annotators = CountTarget::parse("How many annotators tagged each text?").unwrap();
        assert!(annotators.matches("Each text was labeled by three annotators."));
        assert!(!annotators.matches("We took a three word window as a feature."));
        assert!(!annotators.matches("Annotation used 3.5 annotators."));
        assert!(!annotators.matches("We trained three annotation models."));
        assert!(!annotators.matches("We retained 100% annotators."));
        assert!(!annotators.matches("We retained 100‰ annotators."));
        assert!(!annotators.matches("We retained 100％ annotators."));
        assert!(!annotators.matches("The paper is on page 100. Annotators reviewed it."));
        assert!(!annotators.matches("The sample size was 100; annotators reviewed it."));
        let users = CountTarget::parse("How many users were included?").unwrap();
        assert!(!users.matches("A system is available to 24/7 users."));
        assert!(!users.matches("A system is available to 24 / 7 users."));
        assert!(!users.matches("The number ranged from 100 - 200 users."));
        assert!(!users.matches("The number ranged from 100–200 users."));
        assert!(!users.matches("The number ranged from 100 – 200 users."));
        assert!(!users.matches("The ratio was 1:3 users per test device."));
        assert!(!users.matches("The ratio was 1 : 3 users per test device."));
        let distinct =
            CountTarget::parse("How many different annotators tagged each text?").unwrap();
        assert_eq!(distinct.noun, "annotator");
        assert!(distinct.matches("Each text was labeled by three annotators."));
        assert!(!distinct.matches("The study used three different annotation models."));
        let people = CountTarget::parse("How many participants tried this game?").unwrap();
        assert!(people.matches("We recruited 100 crowdworkers for the task."));
        assert!(!people.matches("The system processed 100 crowdworkers."));
        assert!(CountTarget::parse("How are annotators recruited?").is_none());
    }

    #[test]
    fn count_relation_keeps_the_dataset_split_with_the_entity() {
        let training = CountTarget::parse("How many training samples were used?").unwrap();
        assert!(training.matches("The dataset has 280,000 training\nsamples."));
        assert!(training.matches("The dataset has 280,000 train samples."));
        assert!(!training.matches("The experiment ran for 12 training epochs."));
        assert!(!training.matches("The dataset has 12,000 test samples."));
        assert!(!training.matches("The dataset has 400,000 samples overall."));
    }
}
