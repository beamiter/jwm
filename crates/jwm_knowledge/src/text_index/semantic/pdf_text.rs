//! Select distinct, page-local evidence for ordinary PDF questions.

use super::{CHUNK_BYTES, Passage, TextIndexError, check_active, collect_passages_from};
use crate::{count_evidence::CountTarget, evaluation_criterion};
use jwm_content_index::{EnglishQuestionMatch, english_question_evidence_batch};
use jwm_file_core::Cancellation;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
    ops::Range,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Other,
    Data,
    Methods,
    Evaluation,
    Results,
    Outlook,
    References,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    General,
    DataQuantity,
    Metrics,
    Evaluation,
    Criterion,
    Comparison,
    Outlook,
    References,
}

impl Intent {
    fn parse(question: &str, term_count: usize) -> Self {
        let words = words(question);
        let any = |forms: &[&str]| forms.iter().any(|form| words.contains(*form));
        if any(&[
            "references",
            "bibliography",
            "bibliographic",
            "cited",
            "citations",
            "cite",
        ]) {
            Self::References
        } else if any(&[
            "future",
            "limitation",
            "limitations",
            "drawbacks",
            "outlook",
        ]) || (any(&["possible", "further", "potential"])
            && any(&["improve", "improvements", "extensions"]))
        {
            Self::Outlook
        } else if any(&[
            "size", "length", "number", "average", "mean", "many", "count", "counts",
        ]) && any(&[
            "dataset",
            "datasets",
            "data",
            "corpus",
            "sentences",
            "words",
            "samples",
            "examples",
            "documents",
            "tokens",
            "records",
            "participants",
        ]) {
            Self::DataQuantity
        } else if any(&["metric", "metrics", "measures"]) {
            Self::Metrics
        } else if term_count >= 4
            && question
                .split_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("how"))
            && any(&[
                "evaluate",
                "evaluated",
                "evaluation",
                "measured",
                "assess",
                "assessed",
            ])
            && !any(&["compare", "comparison", "versus", "vs"])
        {
            Self::Evaluation
        } else if evaluation_criterion::subject(question).is_some()
            && !any(&["compare", "comparison", "versus", "vs"])
        {
            Self::Criterion
        } else if any(&[
            "performance",
            "improvement",
            "compare",
            "comparison",
            "outperform",
            "baseline",
            "results",
            "accuracy",
            "score",
            "scores",
        ]) {
            Self::Comparison
        } else {
            Self::General
        }
    }

    fn section_score(self, section: Section) -> i32 {
        match (self, section) {
            (Self::References, Section::References) => 24,
            (_, Section::References) => -75,
            (Self::DataQuantity, Section::Data) => 38,
            (Self::Metrics | Self::Evaluation | Self::Criterion, Section::Evaluation) => 24,
            (Self::Comparison, Section::Results) => 30,
            (Self::Comparison, Section::Evaluation) => 10,
            (Self::Outlook, Section::Outlook) => 54,
            _ => 0,
        }
    }

    fn shape_score(self, text: &str) -> i32 {
        if matches!(self, Self::General | Self::References) {
            return 0;
        }
        let words = words(text);
        let any = |forms: &[&str]| forms.iter().any(|form| words.contains(*form));
        let count =
            |forms: &[&str]| forms.iter().filter(|form| words.contains(**form)).count() as i32;
        match self {
            Self::DataQuantity => {
                let quantities = count(&[
                    "corpus",
                    "dataset",
                    "sentences",
                    "words",
                    "samples",
                    "tokens",
                    "examples",
                    "statistics",
                ]);
                let numeric = words
                    .iter()
                    .filter(|word| {
                        word.bytes().all(|byte| byte.is_ascii_digit()) && word.len() >= 2
                    })
                    .count();
                if quantities > 0 && numeric > 0 {
                    5 + quantities.min(4) * 4
                } else {
                    0
                }
            }
            Self::Criterion if evaluation_criterion::has_criterion(text) => {
                let comparison =
                    any(&["compare", "compared", "comparison"]) && any(&["with", "against"]);
                110 + 45 * i32::from(comparison)
            }
            Self::Metrics | Self::Evaluation => {
                let mut names = count(&[
                    "accuracy",
                    "precision",
                    "recall",
                    "specificity",
                    "sensitivity",
                    "auc",
                    "f1",
                    "rouge",
                    "bleu",
                    "rmse",
                    "mae",
                    "perplexity",
                    "mrr",
                    "ndcg",
                    "wer",
                    "cer",
                ]);
                if self == Self::Evaluation {
                    names += count(&["spearman", "pearson", "kendall", "retention"]);
                }
                let terms = count(&["metric", "metrics", "measure", "measures", "defined"]);
                // A group of named measures is stronger than prose that only
                // mentions an evaluation or the word "metrics" repeatedly.
                terms * 3 + names.min(4) * 6 + 24 * i32::from(names >= 2)
            }
            Self::Comparison => {
                count(&[
                    "baseline",
                    "baselines",
                    "comparison",
                    "compared",
                    "outperforms",
                    "better",
                    "versus",
                    "vs",
                    "improvement",
                    "gains",
                ])
                .min(5)
                    * 4
            }
            Self::Outlook
                if any(&[
                    "further",
                    "limitation",
                    "limitations",
                    "perspective",
                    "future",
                    "direction",
                    "directions",
                    "improvements",
                ]) =>
            {
                24
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
#[test]
fn evaluation_ranking_requires_a_specific_question() {
    assert!(matches!(
        Intent::parse(
            "How are models evaluated in this human-machine communication game?",
            6
        ),
        Intent::Evaluation
    ));
    assert!(matches!(
        Intent::parse("How is evaluation performed?", 2),
        Intent::General
    ));
    assert!(matches!(
        Intent::parse("Which evaluation metrics are used?", 4),
        Intent::Metrics
    ));
    assert!(matches!(
        Intent::parse(
            "How do they compare the evaluated model with existing methods?",
            6
        ),
        Intent::Comparison
    ));
}

fn words(text: &str) -> HashSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn heading(line: &str, follows_number: bool) -> Option<Section> {
    let line = line.trim();
    let (numbered, label) =
        line.split_once(char::is_whitespace)
            .map_or((false, line), |(head, tail)| {
                if head.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && head.bytes().all(|ch| ch.is_ascii_digit() || ch == b'.')
                {
                    (true, tail.trim())
                } else {
                    (false, line)
                }
            });
    let label = label.trim_end_matches(':').to_lowercase();
    let heading = match label.as_str() {
        "references" | "bibliography" | "works cited" => Section::References,
        "dataset" | "datasets" | "data" | "data description" | "data collection"
        | "dataset statistics" | "corpus" | "corpora" => Section::Data,
        "method" | "methods" | "methodology" | "approach" | "proposed method" => Section::Methods,
        "evaluation"
        | "evaluation metrics"
        | "evaluation protocol"
        | "qualitative evaluation"
        | "quantitative evaluation"
        | "experiments"
        | "experimental setup"
        | "experimental evaluation" => Section::Evaluation,
        "results"
        | "experimental results"
        | "results and discussion"
        | "discussion"
        | "performance comparison"
        | "comparison" => Section::Results,
        "conclusion"
        | "conclusions"
        | "conclusion and future work"
        | "conclusions and future work"
        | "future work"
        | "limitations"
        | "limitations and future work" => Section::Outlook,
        "abstract" | "introduction" | "related work" | "background" | "acknowledgements"
        | "acknowledgments" | "appendix" => Section::Other,
        _ => return None,
    };
    // A bare label such as "Data" or "Comparison" can also appear in a row.
    // Require a separate section number for these especially short labels.
    (numbered || follows_number || !matches!(label.as_str(), "data" | "method" | "comparison"))
        .then_some(heading)
}

#[derive(Clone)]
struct Candidate<'a> {
    passage: Passage<'a>,
    terms: Vec<usize>,
    score: i32,
}

#[derive(Default)]
pub(super) struct Ranked<'a> {
    pub initial: Vec<(Passage<'a>, usize)>,
    pub reserve: Vec<(Passage<'a>, usize)>,
}

const MAX_PDF_PASSAGES: usize = 4;
const FOCUS_BYTES: usize = 960;
const ANCHOR_BUCKET_BYTES: usize = 420;
const COUNT_RELATION_WEIGHT: i32 = 64;
pub(super) const CUT_SENTENCE_BYTES: usize = 160;

/// A fixed-size window can end in the middle of a printed word. Complete that
/// sentence when it ends nearby in the same paragraph of the original page.
pub(super) fn cut_sentence_end(text: &str, end: usize) -> Option<usize> {
    let before = text.get(..end)?.chars().next_back()?;
    let remaining = text.get(end..)?;
    if !before.is_ascii_alphabetic()
        || !remaining
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        return None;
    }
    let limit = remaining.floor_char_boundary(CUT_SENTENCE_BYTES.min(remaining.len()));
    let mut carried = 0;
    for (index, line) in remaining[..limit].split_inclusive('\n').enumerate() {
        if index > 0
            && (line.trim().is_empty() || section_number(line) || heading(line, false).is_some())
        {
            break;
        }
        for (position, ch) in line.char_indices() {
            if !matches!(ch, '.' | '?' | '!' | '。' | '？' | '！') {
                continue;
            }
            let after = position + ch.len_utf8();
            let closers = line[after..]
                .chars()
                .take_while(|ch| matches!(ch, '"' | '”' | '\'' | '’' | ')' | '）' | ']' | '】'))
                .map(char::len_utf8)
                .sum::<usize>();
            let finish = carried + after + closers;
            let next = remaining[finish..].chars().next();
            if next.is_none_or(char::is_whitespace) {
                let before_stop = &text[..end + carried + position];
                let word = before_stop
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
                return Some(end + finish);
            }
        }
        carried += line.len();
    }
    None
}

/// Keep a complete finite list if a selected PDF window cuts through it.
/// Both ends remain on the same physical page and in the original text.
pub(super) fn complete_truncated_list(
    question: &str,
    text: &str,
    current: &Range<usize>,
) -> Option<Range<usize>> {
    let first = question.split_whitespace().next()?;
    if !["what", "which", "list", "name"]
        .iter()
        .any(|word| first.eq_ignore_ascii_case(word))
        || current.end >= text.len()
    {
        return None;
    }
    let start = text.ceil_char_boundary(current.end.saturating_sub(360).max(current.start));
    let end = text.floor_char_boundary(current.end.saturating_add(384).min(text.len()));
    let candidate = crate::enumeration::find_enumeration(question, [(1, &text[start..end])])?;
    let exact = start + candidate.range_in_passage.start..start + candidate.range_in_passage.end;
    if exact.start > 0 && !text[..exact.start].trim_end().ends_with(['.', '?', '!']) {
        return None;
    }
    // Only recover a list which already begins in the selected passage. The
    // original count, wording, and every listed item remain together.
    (exact.start < current.end && exact.end > current.end && exact.len() <= 600).then_some(exact)
}

#[cfg(test)]
#[test]
fn completes_a_cut_list_on_the_original_page_only() {
    let intro = "The corpus was collected by field staff. ";
    let list = "We used two botanical datasets: Cedar and Pine.";
    let end = " The discussion follows.";
    let page = format!("{intro}{list}{end}");
    let cut = page.find("Cedar").unwrap() + "Cedar".len();
    let range =
        complete_truncated_list("What are the botanical datasets?", &page, &(0..cut)).unwrap();
    assert_eq!(&page[range], list);
    assert!(complete_truncated_list("What are the training methods?", &page, &(0..cut)).is_none());
    assert!(
        complete_truncated_list("What are the botanical datasets?", &page[..cut], &(0..cut))
            .is_none()
    );
}

/// Score a word split by a printed line-end hyphen at its original page range.
/// Neither the stored page nor the text passed for citation is rewritten.
pub(super) fn add_wrapped_matches(
    pages: &[(u32, String)],
    terms: &[String],
    matches_by_page: &mut BTreeMap<u32, Vec<EnglishQuestionMatch>>,
    cancel: &Cancellation,
) -> Result<(), TextIndexError> {
    let mut joins = Vec::new();
    for (page, text) in pages {
        check_active(cancel)?;
        joins.extend(
            wrapped_words(text)
                .into_iter()
                .map(|(range, word)| (*page, range, word)),
        );
    }
    if joins.is_empty() {
        return Ok(());
    }
    let words: Vec<_> = joins.iter().map(|(_, _, word)| word.as_str()).collect();
    let matched = english_question_evidence_batch(&words, terms, cancel);
    check_active(cancel)?;
    for ((page, range, word), matched) in joins.into_iter().zip(matched?) {
        if let Some(token) = matched.iter().find(|item| item.range == (0..word.len())) {
            matches_by_page
                .entry(page)
                .or_default()
                .push(EnglishQuestionMatch {
                    range,
                    term: token.term,
                });
        }
    }
    for matches in matches_by_page.values_mut() {
        matches.sort_unstable_by_key(|item| (item.range.start, item.range.end, item.term));
        matches.dedup_by(|a, b| a.term == b.term && a.range == b.range);
    }
    Ok(())
}

fn wrapped_words(text: &str) -> Vec<(Range<usize>, String)> {
    let mut joins = Vec::new();
    for (at, hyphen) in text.match_indices(['-', '‐', '\u{00ad}']) {
        let right = at + hyphen.len() + 1;
        if text.as_bytes().get(right - 1) != Some(&b'\n') {
            continue;
        }
        let left = text[..at]
            .char_indices()
            .rev()
            .take_while(|(_, ch)| ch.is_alphabetic())
            .last()
            .map_or(at, |(i, _)| i);
        let tail = &text[right..];
        let end = right
            + tail
                .find(|ch: char| !ch.is_alphabetic())
                .unwrap_or(tail.len());
        let prefix = &text[left..at];
        let suffix = &text[right..end];
        if prefix.chars().count() >= 2
            && suffix.chars().count() >= 2
            && suffix.chars().next().is_some_and(char::is_lowercase)
        {
            joins.push((left..end, format!("{prefix}{suffix}")));
        }
    }
    joins
}

/// Rank plain PDF windows without altering any page text or byte offsets.
/// A supplied semantic anchor remains the first, independently selected range.
pub(super) fn rank<'a>(
    pages: &'a [(u32, String)],
    windows: &[Passage<'a>],
    matches_by_page: &BTreeMap<u32, Vec<EnglishQuestionMatch>>,
    query: &str,
    term_count: usize,
    preferred: Option<(u32, Range<usize>)>,
    cancel: &Cancellation,
) -> Result<Ranked<'a>, TextIndexError> {
    let intent = Intent::parse(query, term_count);
    let count_target = CountTarget::parse(query);
    let mut frequency = vec![0usize; term_count];
    for item in matches_by_page.values().flatten() {
        frequency[item.term] += 1;
    }
    let weights: Vec<_> = frequency
        .into_iter()
        .map(|count| match count {
            0..=2 => 13,
            3..=8 => 11,
            9..=32 => 9,
            _ => 7,
        })
        .collect();
    let mut candidates = Vec::new();
    let mut continued_section = Section::Other;
    for (page, text) in pages {
        check_active(cancel)?;
        let found = matches_by_page.get(page).map_or(&[][..], Vec::as_slice);
        let (sections, next) = section_spans(text, continued_section);
        continued_section = next;
        let mut page_windows: Vec<_> = windows
            .iter()
            .filter(|passage| passage.page == *page)
            .cloned()
            .collect();
        for (range, section) in &sections {
            if *section != Section::Other && *section != Section::References && range.len() >= 100 {
                collect_passages_from(&mut page_windows, *page, &text[range.clone()], range.start);
                if intent == Intent::Outlook
                    && *section == Section::Outlook
                    && range.len() > CHUNK_BYTES
                {
                    let start = text.ceil_char_boundary(range.end - CHUNK_BYTES);
                    if let Some(passage) = make_passage(*page, text, start..range.end) {
                        page_windows.push(passage);
                    }
                }
            }
        }
        let mut bucket = None;
        for token in found {
            let next = token.range.start / ANCHOR_BUCKET_BYTES;
            if bucket == Some(next) {
                continue;
            }
            bucket = Some(next);
            let start = text.floor_char_boundary(token.range.start.saturating_sub(260));
            let end = text.floor_char_boundary((start + FOCUS_BYTES).min(text.len()));
            let (start, end) = line_edges(text, start, end);
            if let Some(passage) = make_passage(*page, text, start..end) {
                page_windows.push(passage);
            }
        }
        let mut seen = HashSet::new();
        for passage in page_windows {
            if !seen.insert((passage.range.start, passage.range.end)) {
                continue;
            }
            // A window crossing a section boundary receives proportional
            // credit for the evidence inside each section.
            let section_score = sections
                .iter()
                .map(|(range, section)| {
                    overlap(range, &passage.range) as i32 * intent.section_score(*section)
                })
                .sum::<i32>()
                / passage.range.len() as i32;
            if let Some(candidate) = score(
                passage,
                found,
                &weights,
                intent,
                section_score,
                count_target.as_ref(),
            ) {
                candidates.push(candidate);
            }
        }
    }
    let mut used = HashSet::new();
    let has_preferred = preferred.is_some();
    let mut occupied = Vec::new();
    if let Some((page, range)) = preferred {
        if let Some(matches) = matches_by_page.get(&page) {
            used.extend(
                matches
                    .iter()
                    .filter(|item| item.range.start >= range.start && item.range.end <= range.end)
                    .map(|item| item.term),
            );
        }
        occupied.push((page, range));
    }
    let key =
        |candidate: &Candidate<'_>, used: &HashSet<usize>, occupied: &[(u32, Range<usize>)]| {
            let novelty: i32 = candidate
                .terms
                .iter()
                .filter(|term| !used.contains(*term))
                .map(|term| weights[*term] / 2)
                .sum();
            let new_page = !occupied
                .iter()
                .any(|(page, _)| *page == candidate.passage.page);
            (
                candidate.score + novelty + 8 * i32::from(new_page),
                Reverse(candidate.passage.page),
                Reverse(candidate.passage.range.start),
            )
        };
    let mut ranked = Ranked::default();
    while ranked.initial.len() < MAX_PDF_PASSAGES - usize::from(has_preferred) {
        check_active(cancel)?;
        let best = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                !occupied.iter().any(|(page, range)| {
                    *page == candidate.passage.page && overlap(range, &candidate.passage.range) > 0
                })
            })
            .max_by_key(|(_, candidate)| key(candidate, &used, &occupied))
            .map(|(index, _)| index);
        let Some(index) = best else { break };
        let candidate = candidates.swap_remove(index);
        occupied.push((candidate.passage.page, candidate.passage.range.clone()));
        used.extend(candidate.terms.iter().copied());
        ranked
            .initial
            .push((candidate.passage, candidate.terms.len()));
    }
    candidates.retain(|candidate| {
        !occupied.iter().any(|(page, range)| {
            *page == candidate.passage.page && overlap(range, &candidate.passage.range) > 0
        })
    });
    candidates.sort_unstable_by_key(|candidate| Reverse(key(candidate, &used, &occupied)));
    check_active(cancel)?;
    // Keep the highest-ranked fitting option for any remaining byte budget.
    // A later candidate of equal or greater size cannot improve that choice.
    let mut shortest = CHUNK_BYTES + 1;
    for candidate in candidates {
        if candidate.passage.text.len() < shortest {
            shortest = candidate.passage.text.len();
            ranked
                .reserve
                .push((candidate.passage, candidate.terms.len()));
        }
    }
    // Preserve the existing primary anchor. A unique query-matched numbered
    // section may donate a complete following paragraph to optional slots.
    let headings = heading_passages(pages, matches_by_page, term_count, cancel)?;
    if let [heading] = headings.as_slice() {
        let primary = occupied.first();
        if primary.is_none_or(|(page, range)| {
            *page != heading.0.page || overlap(range, &heading.0.range) == 0
        }) {
            let original = std::mem::take(&mut ranked.initial);
            let mut selected = original.first().cloned().into_iter().collect::<Vec<_>>();
            if selected.iter().all(|(passage, _)| {
                passage.page != heading.0.page || overlap(&passage.range, &heading.0.range) == 0
            }) {
                selected.push(heading.clone());
                for candidate in original.into_iter().skip(1) {
                    if selected.len() == MAX_PDF_PASSAGES - usize::from(has_preferred) {
                        break;
                    }
                    if selected.iter().all(|(passage, _)| {
                        passage.page != candidate.0.page
                            || overlap(&passage.range, &candidate.0.range) == 0
                    }) {
                        selected.push(candidate);
                    }
                }
                ranked.reserve.retain(|(candidate, _)| {
                    selected.iter().all(|(passage, _)| {
                        passage.page != candidate.page
                            || overlap(&passage.range, &candidate.range) == 0
                    })
                });
            } else {
                selected = original;
            }
            ranked.initial = selected;
        }
    }
    Ok(ranked)
}

fn heading_number(text: &str) -> bool {
    let text = text.trim();
    let trimmed = text.strip_suffix('.').unwrap_or(text);
    if trimmed.len() > 8 {
        return false;
    }
    let components = trimmed.split('.').collect::<Vec<_>>();
    (1..=3).contains(&components.len())
        && components.iter().all(|part| {
            (1..=2).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn inline_section_heading(line: &str) -> bool {
    let line = line.trim();
    if line.len() > 128 {
        return false;
    }
    let Some((number, label)) = line.split_once(char::is_whitespace) else {
        return false;
    };
    // A single component followed by a period is also an ordinary list item.
    if number.ends_with('.') && !number[..number.len() - 1].contains('.') {
        return false;
    }
    heading_number(number)
        && label.len() <= 96
        && (1..=8).contains(&label.split_whitespace().count())
        && label.chars().next().is_some_and(char::is_uppercase)
        && !label
            .chars()
            .any(|ch| matches!(ch, '.' | '?' | '!' | ';' | ':'))
}

fn heading_passages<'a>(
    pages: &'a [(u32, String)],
    matched: &BTreeMap<u32, Vec<EnglishQuestionMatch>>,
    term_count: usize,
    cancel: &Cancellation,
) -> Result<Vec<(Passage<'a>, usize)>, TextIndexError> {
    if !(2..=8).contains(&term_count) {
        return Ok(Vec::new());
    }
    let mut output = Vec::new();
    for (page, text) in pages {
        check_active(cancel)?;
        let mut offset = 0;
        let mut previous = "";
        let sections = section_spans(text, Section::Other).0;
        for line in text.split_inclusive('\n') {
            let first = offset;
            offset += line.len();
            let trimmed = line.trim();
            if trimmed.len() > 128 {
                previous = "";
                continue;
            }
            let label = trimmed
                .split_once(char::is_whitespace)
                .and_then(|(number, label)| heading_number(number).then_some(label))
                .or_else(|| heading_number(previous).then_some(trimmed));
            previous = trimmed;
            let Some(label) = label else {
                continue;
            };
            if label.len() > 96
                || !(2..=8).contains(&label.split_whitespace().count())
                || label
                    .chars()
                    .any(|ch| matches!(ch, '.' | '?' | '!' | ';' | ':'))
            {
                continue;
            }
            if sections.iter().any(|(range, section)| {
                *section == Section::References && overlap(range, &(first..offset)) != 0
            }) {
                continue;
            }
            let terms = matched
                .get(page)
                .into_iter()
                .flatten()
                .filter(|item| item.range.start >= first && item.range.end <= offset)
                .map(|item| item.term)
                .collect::<HashSet<_>>();
            if terms.len() != term_count {
                continue;
            }
            // Require both directions of content coverage. A matching topic
            // inside a wrapped narrative line does not make it a heading.
            let Some(content) =
                crate::text_index::search_question_terms(&format!("What is {label}?"))?
            else {
                continue;
            };
            let label_offset = first + line.find(label).unwrap();
            let content_matches = english_question_evidence_batch(&[label], &content, cancel)?;
            if content_matches[0].is_empty()
                || content_matches[0].iter().any(|token| {
                    !matched.get(page).into_iter().flatten().any(|item| {
                        item.range
                            == (label_offset + token.range.start..label_offset + token.range.end)
                    })
                })
            {
                continue;
            }
            let limit = text.floor_char_boundary((first + 600).min(text.len()));
            if offset >= limit {
                continue;
            }
            let mut paragraph_limit = limit;
            let mut body_offset = offset;
            for body_line in text[offset..limit].split_inclusive('\n') {
                if body_line.trim().is_empty()
                    || section_number(body_line.trim())
                    || inline_section_heading(body_line)
                {
                    paragraph_limit = body_offset;
                    break;
                }
                body_offset += body_line.len();
            }
            let mut end = None;
            for (at, ch) in text[offset..paragraph_limit].char_indices() {
                let finish = offset + at + ch.len_utf8();
                if !matches!(ch, '.' | '?' | '!')
                    || !text[finish..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace)
                {
                    continue;
                }
                let word = text[..offset + at]
                    .rsplit(|ch: char| !ch.is_alphabetic())
                    .next()
                    .unwrap_or_default();
                if ch == '.'
                    && ["al", "e", "g", "fig", "eq", "vs", "no"]
                        .iter()
                        .any(|abbr| word.eq_ignore_ascii_case(abbr))
                {
                    continue;
                }
                end = Some(finish);
            }
            let Some(end) = end else {
                continue;
            };
            if end <= offset || end - offset < 48 {
                continue;
            }
            if let Some(passage) = make_passage(*page, text, first..end) {
                output.push((passage, terms.len()));
            }
        }
    }
    Ok(output)
}

fn section_spans(text: &str, initial: Section) -> (Vec<(Range<usize>, Section)>, Section) {
    let mut offset = 0;
    let mut start = 0;
    let mut section = initial;
    let mut after_number = false;
    let mut spans = Vec::new();
    for line in text.split_inclusive('\n') {
        if let Some(next) = heading(line, after_number) {
            if offset > start {
                spans.push((start..offset, section));
            }
            start = offset;
            section = next;
        }
        after_number = section_number(line);
        offset += line.len();
    }
    if start < text.len() {
        spans.push((start..text.len(), section));
    }
    (spans, section)
}

fn section_number(line: &str) -> bool {
    let trimmed = line.trim().trim_end_matches('.');
    trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && trimmed.bytes().all(|ch| ch.is_ascii_digit() || ch == b'.')
}

fn line_edges(text: &str, start: usize, end: usize) -> (usize, usize) {
    let first = text.ceil_char_boundary(start.saturating_sub(60));
    let limit = text.floor_char_boundary((end + 100).min(text.len()));
    let start = text[first..start]
        .rfind('\n')
        .map_or(start, |index| first + index + 1);
    let end = text[end..limit].find('\n').map_or(end, |index| end + index);
    (start, end)
}

fn make_passage(page: u32, source: &str, range: Range<usize>) -> Option<Passage<'_>> {
    let raw = source.get(range.clone())?;
    let text = raw.trim();
    let start = range.start + raw.len() - raw.trim_start().len();
    (!text.is_empty() && text.len() <= CHUNK_BYTES).then_some(Passage {
        page,
        range: start..start + text.len(),
        text,
    })
}

fn overlap(a: &Range<usize>, b: &Range<usize>) -> usize {
    a.end.min(b.end).saturating_sub(a.start.max(b.start))
}

fn score<'a>(
    passage: Passage<'a>,
    found: &[EnglishQuestionMatch],
    weights: &[i32],
    intent: Intent,
    section_score: i32,
    count_target: Option<&CountTarget>,
) -> Option<Candidate<'a>> {
    let start = found.partition_point(|item| item.range.start < passage.range.start);
    let end = found.partition_point(|item| item.range.start < passage.range.end);
    let selected = &found[start..end];
    let mut terms = selected
        .iter()
        .filter(|item| item.range.end <= passage.range.end)
        .map(|item| item.term)
        .collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    if terms.is_empty() && section_score < 30 {
        return None;
    }
    let shape = intent.shape_score(passage.text);
    if terms.is_empty() && !(section_score >= 30 && shape >= 16) {
        return None;
    }
    let mut compact = 0;
    // Two overlapping 288-byte grids reward evidence with nearby query terms.
    for shift in [0, 144] {
        let mut bucket = None;
        let mut local = HashSet::new();
        for item in selected
            .iter()
            .filter(|item| item.range.end <= passage.range.end)
        {
            let next = (item.range.start - passage.range.start + shift) / 288;
            if bucket != Some(next) {
                local.clear();
                bucket = Some(next);
            }
            local.insert(item.term);
            compact = compact.max(local.len());
        }
    }
    let count_relation = count_target.is_some_and(|target| target.matches(passage.text));
    let score: i32 = terms.iter().map(|&term| weights[term]).sum::<i32>()
        + compact as i32 * 10
        + shape
        + section_score
        + COUNT_RELATION_WEIGHT * i32::from(count_relation);
    (score > 0).then_some(Candidate {
        passage,
        terms,
        score,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_line_wraps_keep_original_utf8_ranges() {
        let pages = [(
            3,
            "Résumé: the av-\nerage is 15.5.\nNext section".to_owned(),
        )];
        let terms = ["average".to_owned()];
        let cancel = Cancellation::default();
        let mut matched = BTreeMap::new();
        add_wrapped_matches(&pages, &terms, &mut matched, &cancel).unwrap();
        let [token] = matched[&3].as_slice() else {
            panic!("expected one wrapped term witness")
        };
        assert_eq!(token.term, 0);
        assert_eq!(&pages[0].1[token.range.clone()], "av-\nerage");
        assert!(wrapped_words("200-\n300\nA-\nB").is_empty());
    }

    #[test]
    fn finishes_only_a_word_cut_inside_the_same_pdf_paragraph() {
        let sentence = "The nearest neighbours are listed (e.g. those scoring 0.25).";
        let cut = sentence.find("neighbours").unwrap() + 4;
        let page = format!("{sentence} A different result follows.");
        assert_eq!(cut_sentence_end(&page, cut), Some(sentence.len()));
        assert_eq!(cut_sentence_end(&page, cut - 4), None);
        let broken = "The nearest neighbours\n\n4. Results";
        assert_eq!(cut_sentence_end(broken, cut), None);
        assert_eq!(
            cut_sentence_end("The nearest neighbours\n1.\nIntroduction", cut),
            None
        );
        let distant = format!("The nearest neighbour {}.", "example ".repeat(42));
        assert_eq!(cut_sentence_end(&distant, cut), None);
    }

    #[test]
    fn ranks_smaller_reserve_windows_after_the_initial_passages() {
        let pages = [360, 340, 320, 300, 280, 160]
            .into_iter()
            .enumerate()
            .map(|(index, width)| {
                (
                    index as u32 + 1,
                    format!("Archive {}", "x".repeat(width - 8)),
                )
            })
            .collect::<Vec<_>>();
        let cancel = Cancellation::default();
        let texts = pages
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>();
        let matches =
            english_question_evidence_batch(&texts, &["archive".into()], &cancel).unwrap();
        let matches = pages.iter().map(|(page, _)| *page).zip(matches).collect();
        let mut windows = Vec::new();
        for (page, text) in &pages {
            collect_passages_from(&mut windows, *page, text, 0);
        }
        let ranked = rank(&pages, &windows, &matches, "Archive?", 1, None, &cancel).unwrap();
        let widths = |passages: Vec<(Passage<'_>, usize)>| {
            passages
                .into_iter()
                .map(|(passage, _)| (passage.page, passage.text.len()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            widths(ranked.initial),
            [(1, 360), (2, 340), (3, 320), (4, 300)]
        );
        assert_eq!(widths(ranked.reserve), [(5, 280), (6, 160)]);
    }

    #[test]
    fn outlook_selection_keeps_the_full_conclusion_after_a_boundary() {
        let body = "The implementation compares possible improvements. ".repeat(31);
        let conclusion = "6\nConclusion and future work\nThis approach can predict outcomes. A future direction is to improve explanations for new readers.\n";
        let text =
            format!("{body}\n{conclusion}7\nReferences\nA review of possible improvements.\n");
        let pages = [(1, text)];
        let terms = ["future".into(), "possible".into(), "improvements".into()];
        let cancel = Cancellation::default();
        let mut windows = Vec::new();
        collect_passages_from(&mut windows, 1, &pages[0].1, 0);
        let matches = english_question_evidence_batch(&[&pages[0].1], &terms, &cancel)
            .unwrap()
            .remove(0);
        let matches = BTreeMap::from([(1, matches)]);
        let ranked = rank(
            &pages,
            &windows,
            &matches,
            "What future possible improvements are listed?",
            terms.len(),
            None,
            &cancel,
        )
        .unwrap();
        assert!(
            ranked.initial[0]
                .0
                .text
                .contains("improve explanations for new readers")
        );
        assert!(!ranked.initial[0].0.text.contains("References"));
        for (passage, _) in ranked.initial.into_iter().chain(ranked.reserve) {
            assert_eq!(&pages[0].1[passage.range], passage.text);
        }
    }
}

#[cfg(test)]
mod heading_passage_tests {
    use super::*;
    fn inspect(text: &str) -> usize {
        let pages = [(1, text.to_owned())];
        let terms = ["archive".to_owned(), "reuse".to_owned()];
        let cancel = Cancellation::default();
        let matches = english_question_evidence_batch(&[&pages[0].1], &terms, &cancel).unwrap();
        let matched = [(1, matches.into_iter().next().unwrap())]
            .into_iter()
            .collect();
        heading_passages(&pages, &matched, 2, &cancel)
            .unwrap()
            .len()
    }
    #[test]
    fn accepts_exact_numbered_heading_and_declines_unrelated_or_unstructured_text() {
        assert_eq!(
            inspect(
                "2.3\nArchive Reuse\nThe system stores verified snapshots for later access.\n\n3\nOther\n"
            ),
            1
        );
        assert_eq!(
            inspect(
                "2.3\nArchive Storage\nThe system stores verified snapshots for later access.\n"
            ),
            0
        );
        assert_eq!(
            inspect("Archive Reuse\nThe system stores verified snapshots for later access.\n"),
            0
        );
        assert_eq!(
            inspect(
                "References\n2.3\nArchive Reuse\nThe system stores verified snapshots for later access.\n"
            ),
            0
        );
    }
    #[test]
    fn does_not_treat_a_topical_wrapped_sentence_as_a_heading() {
        assert_eq!(
            inspect(
                "2\nArchive Reuse is a general engineering topic\nThe unrelated body is unrelated to this question.\n"
            ),
            0
        );
    }
    #[test]
    fn candidate_stops_before_an_inline_next_section() {
        let pages = [(1, "3.2 Archive Reuse\nThe system preserves original records for reliable reuse.\n3.3 Different Experiment\nLater participants saw unrelated treatment conditions.\n".to_owned())];
        let terms = ["archive".to_owned(), "reuse".to_owned()];
        let cancel = Cancellation::default();
        let matches = english_question_evidence_batch(&[&pages[0].1], &terms, &cancel).unwrap();
        let matched = [(1, matches.into_iter().next().unwrap())]
            .into_iter()
            .collect();
        let candidates = heading_passages(&pages, &matched, 2, &cancel).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].0.text.contains("reliable reuse."));
        assert!(!candidates[0].0.text.contains("Different Experiment"));
        assert!(!candidates[0].0.text.contains("Later participants"));
        assert!(inline_section_heading("3.3 Different Experiment"));
        assert!(inline_section_heading("4 Different Experiment"));
        assert!(!inline_section_heading("1. Reuse original records"));
        assert!(!inline_section_heading("3.3 million original records"));
        assert!(!inline_section_heading("3.3 Different Experiment ended."));
    }

    #[test]
    fn section_numbers_have_bounded_nonempty_components() {
        for number in ["1", "2.3", "2.3.", "12.34.56"] {
            assert!(heading_number(number), "{number}");
        }
        for number in [
            "",
            "123",
            "1..2",
            "2..",
            ".2",
            "1.2.3.4",
            "IV",
            "2/3",
            "999999999",
        ] {
            assert!(!heading_number(number), "{number}");
        }
    }

    #[test]
    fn bounds_numbered_heading_prefix_before_slicing() {
        let page = format!(
            "{} Archive Reuse\nThe system stores verified snapshots for later access.\n",
            "1".repeat(700)
        );
        assert!(std::panic::catch_unwind(|| inspect(&page)).is_ok());
    }
}
