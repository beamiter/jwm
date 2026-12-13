//! Resolve explicit PDF table bindings using visible headers and cell offsets.

use super::{
    AnswerError, Claim, EvidenceContext, Generation, PreparedSources, TableCalculation, TableField,
    TableOperand, VerifiedPassage, check_active,
};
use jwm_pdf::{TableGrid, TableRowGroup, TableText};
use std::{collections::HashSet, ops::Range, path::Path};

mod difference;
mod extremum;

const MAX_LABELS: usize = 64;
const MAX_CELLS: usize = 6;
const METRICS: &[&str] = &[
    "f1",
    "bleu",
    "rouge",
    "accuracy",
    "precision",
    "recall",
    "mrr",
    "wer",
    "cer",
    "latency",
    "efficiency",
    "gain",
    "rate",
    "throughput",
];
const LANGUAGES: &[(&str, &str, &str)] = &[
    ("DE", "German", "德语"),
    ("EN", "English", "英语"),
    ("ES", "Spanish", "西班牙语"),
    ("ET", "Estonian", "爱沙尼亚语"),
    ("FI", "Finnish", "芬兰语"),
    ("FR", "French", "法语"),
    ("HR", "Croatian", "克罗地亚语"),
    ("IT", "Italian", "意大利语"),
    ("LT", "Lithuanian", "立陶宛语"),
    ("LV", "Latvian", "拉脱维亚语"),
    ("SL", "Slovenian", "斯洛文尼亚语"),
    ("SV", "Swedish", "瑞典语"),
];
const SYNTAX: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "by",
    "did",
    "do",
    "does",
    "for",
    "from",
    "give",
    "in",
    "is",
    "of",
    "on",
    "or",
    "that",
    "the",
    "these",
    "to",
    "using",
    "was",
    "were",
    "what",
    "which",
    "with",
    "value",
    "values",
    "score",
    "scores",
    "reported",
    "report",
    "printed",
    "show",
    "given",
    "achieve",
    "achieves",
    "get",
    "has",
    "have",
    "per",
    "row",
    "rows",
    "column",
    "columns",
    "list",
    "listed",
    "name",
    "names",
    "label",
    "labels",
    "each",
    "used",
    "authors",
    "experiment",
    "experiments",
    "tested",
    "compared",
    "according",
    "表",
    "表格",
    "根据",
    "请",
    "在",
    "中",
    "里",
    "的",
    "和",
    "是",
    "为",
    "什么",
    "多少",
    "哪个",
    "哪些",
    "得分",
    "分数",
    "数值",
    "成绩",
    "列出",
    "列表",
    "名称",
    "行",
    "列",
    "使用",
    "使用了",
    "比较",
    "报告",
    "所有",
];

struct Question {
    words: Vec<String>,
    codes: HashSet<String>,
    number: Option<u32>,
    number_mentions: Vec<Range<usize>>,
    version_mentions: Vec<Range<usize>>,
    table: bool,
    listing: bool,
    value: bool,
    operation: bool,
    difference: Option<difference::Request>,
}

impl Question {
    fn new(text: &str) -> Self {
        let words = tokens(text);
        let number_mentions: Vec<_> = words
            .windows(2)
            .enumerate()
            .filter_map(|(index, pair)| {
                (matches!(pair[0].as_str(), "table" | "表") && pair[1].parse::<u32>().is_ok())
                    .then_some(index..index + 2)
            })
            .collect();
        let short_mentions: Vec<_> = words
            .iter()
            .enumerate()
            .filter_map(|(index, word)| {
                word.strip_prefix("table")?
                    .parse::<u32>()
                    .ok()
                    .map(|_| index..index + 1)
            })
            .collect();
        let plural_mentions = words
            .windows(4)
            .enumerate()
            .filter(|(_, phrase)| {
                phrase[0] == "tables"
                    && phrase[2] == "and"
                    && phrase[1].parse::<u32>().is_ok()
                    && phrase[3].parse::<u32>().is_ok()
            })
            .flat_map(|(start, _)| [start..start + 2, start + 3..start + 4]);
        let mut number_mentions: Vec<_> = number_mentions
            .into_iter()
            .chain(short_mentions)
            .chain(plural_mentions)
            .collect();
        number_mentions.sort_by_key(|range| range.start);
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        let literal_ids = text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.');
        let version_mentions = words
            .windows(2)
            .enumerate()
            .filter_map(|(i, pair)| {
                let (record, revision) = pair[1].split_once('v')?;
                (pair[0].len() == 4
                    && digits(&pair[0])
                    && (4..=5).contains(&record.len())
                    && digits(record)
                    && digits(revision)
                    && literal_ids.clone().any(|word| {
                        word.trim_matches('.')
                            .eq_ignore_ascii_case(&format!("{}.{}", pair[0], pair[1]))
                    }))
                .then_some(i..i + 2)
            })
            .collect();
        let ids: HashSet<_> = number_mentions
            .iter()
            .filter_map(|range| {
                words[range.end - 1]
                    .trim_start_matches("table")
                    .parse::<u32>()
                    .ok()
            })
            .collect();
        let number = (ids.len() == 1).then(|| *ids.iter().next().unwrap());
        let table = !ids.is_empty()
            || ["table", "tables", "表", "表格"]
                .iter()
                .any(|name| has(&words, name));
        let listing = ["list", "which", "what", "name", "哪些", "列出", "有哪些"]
            .iter()
            .any(|cue| has(&words, cue))
            && [
                "rows",
                "labels",
                "methods",
                "algorithms",
                "classifiers",
                "languages",
                "models",
                "datasets",
                "行",
                "算法",
                "分类器",
                "方法",
                "语言",
            ]
            .iter()
            .any(|cue| has(&words, cue));
        let value = [
            "score",
            "value",
            "precision",
            "recall",
            "mrr",
            "accuracy",
            "F1",
            "median",
            "average",
            "deviation",
            "BLEU",
            "latency",
            "gain",
            "efficiency",
            "parameters",
            "rate",
            "百分比",
            "得分",
            "分数",
            "数值",
            "多少",
        ]
        .iter()
        .any(|cue| has(&words, cue));
        let operation = ids.len() > 1
            || [
                "best",
                "highest",
                "lowest",
                "largest",
                "smallest",
                "maximum",
                "minimum",
                "difference",
                "minus",
                "subtract",
                "exceed",
                "higher",
                "improvement",
                "sum",
                "total",
                "rank",
                "vs",
                "compare",
                "why",
                "versus",
                "except",
                "excluding",
                "not",
                "最高",
                "最低",
                "最大",
                "最小",
                "最佳",
                "差值",
                "相差",
                "减去",
                "提升",
                "为何",
            ]
            .iter()
            .any(|cue| has(&words, cue));
        let codes = text
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| word.len() == 2 && word.bytes().all(|ch| ch.is_ascii_uppercase()))
            .map(str::to_owned)
            .collect();
        let difference = difference::Request::parse(text, &words);
        Self {
            words,
            codes,
            number,
            number_mentions,
            version_mentions,
            table,
            listing,
            value,
            operation,
            difference,
        }
    }

    fn named_lookups(&self) -> bool {
        self.table && (self.value || self.listing || self.operation)
    }

    fn table_numbers(&self) -> Vec<(u32, Range<usize>)> {
        let mut numbers = Vec::new();
        for span in &self.number_mentions {
            let Ok(number) = self.words[span.end - 1].trim_start_matches("table").parse() else {
                continue;
            };
            if !numbers.iter().any(|(previous, _)| *previous == number) {
                numbers.push((number, span.clone()));
            }
        }
        numbers
    }

    fn base_coverage(&self) -> Vec<bool> {
        let mut covered = vec![false; self.words.len()];
        for range in self.number_mentions.iter().chain(&self.version_mentions) {
            covered[range.clone()].fill(true);
        }
        for phrase in SYNTAX {
            mark(&mut covered, &matches(&self.words, &tokens(phrase)));
        }
        if let Some(request) = &self.difference {
            request.cover(&self.words, &mut covered);
        }
        covered
    }

    fn matches_version(&self, path: &Path) -> bool {
        if self.version_mentions.is_empty() {
            return true;
        }
        let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
            return false;
        };
        self.version_mentions.iter().all(|range| {
            let [series, revision] = &self.words[range.clone()] else {
                return false;
            };
            stem.eq_ignore_ascii_case(&format!("{series}.{revision}"))
        })
    }

    fn matches_caption_scope(
        &self,
        covered: &[bool],
        table: &TableText,
        extension: Option<&str>,
    ) -> Option<bool> {
        let caption = tokens(table.text.lines().next().unwrap_or_default());
        let extension = extension.map(caption_terms);
        let mut used_extension = false;
        let mut start = 0;
        while start < self.words.len() {
            if covered[start] {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < self.words.len() && !covered[end] {
                end += 1;
            }
            // Match the qualifier as written. In particular, words from two
            // different settings must not be assembled into a third setting.
            if !has_tokens(&caption, &self.words[start..end]) {
                let qualifier = &self.words[start..end];
                let witnessed = extension.as_ref().is_some_and(|words| {
                    has_tokens(words, qualifier)
                        || qualifier.iter().enumerate().skip(1).any(|(split, word)| {
                            // A user can place a setting and a measurement
                            // phrase side by side. They must be separately
                            // stated in this same physical table caption.
                            matches!(word.as_str(), "macro" | "micro" | "f1" | "bleu" | "rouge")
                                && has_tokens(&caption, &qualifier[..split])
                                && has_tokens(words, &qualifier[split..])
                        })
                });
                if !witnessed {
                    return None;
                }
                used_extension = true;
            }
            start = end;
        }
        Some(used_extension)
    }

    fn label_hits(&self, label: &str) -> Vec<Range<usize>> {
        let label = label.trim();
        let label_tokens = tokens(label);
        let language = LANGUAGES.iter().find(|(code, name, translated)| {
            label == *code || label.eq_ignore_ascii_case(name) || label == *translated
        });
        let mut hits = Vec::new();
        if language.is_none_or(|(code, _, _)| label != *code || self.codes.contains(*code)) {
            hits.extend(matches(&self.words, &label_tokens));
        }
        if label_tokens == ["std", "deviation"] {
            hits.extend(matches(&self.words, &tokens("standard deviation")));
        }
        if let Some(formula) = spelled_delta(label) {
            hits.extend(matches(&self.words, &formula));
        }
        if let Some((code, name, translated)) = language {
            hits.extend(matches(&self.words, &tokens(name)));
            hits.extend(matches(&self.words, &tokens(translated)));
            if self.codes.contains(*code) {
                hits.extend(matches(&self.words, &tokens(code)));
            }
        }
        hits.sort_by_key(|span| (span.start, span.end));
        hits.dedup();
        hits
    }

    fn row_hits(&self, label: &str) -> Vec<Range<usize>> {
        let mut hits = self.label_hits(label);
        // A trailing bibliographic reference can be omitted when naming a
        // row. The original label is still retained in the answer and quote.
        if let Some((name, note)) = label.trim_end().rsplit_once(" [")
            && let Some(number) = note.strip_suffix(']')
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            hits.extend(self.label_hits(name));
        }
        hits.sort_by_key(|span| (span.start, span.end));
        hits.dedup();
        hits
    }
}

fn spelled_delta(text: &str) -> Option<Vec<String>> {
    let expression = text
        .strip_prefix(['Δ', '∆'])?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let (left, right) = expression.split_once(['−', '-'])?;
    let operand = |symbol: &str| {
        let symbol: String = symbol.split_whitespace().collect();
        (!symbol.is_empty()
            && symbol.len() <= 12
            && symbol.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| symbol.to_ascii_lowercase())
    };
    Some(vec![
        "delta".into(),
        operand(left)?,
        "minus".into(),
        operand(right)?,
    ])
}

fn caption_terms(text: &str) -> Vec<String> {
    let mut input = tokens(text).into_iter().peekable();
    let mut output = Vec::new();
    while let Some(word) = input.next() {
        match word.as_str() {
            "of" | "the" | "a" | "an" => {}
            "averaged" => output.push("average".to_owned()),
            "f" if input.peek().is_some_and(|next| next == "1") => {
                let digit = input.next().unwrap();
                // A PDF subscript can be a separate word. Accept the printed
                // F 1 score notation only in an adjacent score phrase.
                if input
                    .peek()
                    .is_some_and(|next| matches!(next.as_str(), "score" | "scores"))
                {
                    output.push("f1".to_owned());
                } else {
                    output.push(word);
                    output.push(digit);
                }
            }
            _ => output.push(word),
        }
    }
    output
}

#[derive(Clone)]
struct Binding {
    index: usize,
    hits: Vec<Range<usize>>,
}

fn remove_nested(bindings: &mut Vec<Binding>) {
    let all = bindings.clone();
    bindings.retain_mut(|binding| {
        binding.hits.retain(|hit| {
            !all.iter()
                .filter(|other| other.index != binding.index)
                .flat_map(|other| &other.hits)
                .any(|long| long.start <= hit.start && hit.end <= long.end && long != hit)
        });
        !binding.hits.is_empty()
    });
}

enum Lookup {
    NotApplicable,
    Unresolved,
    Labels(Vec<Range<usize>>, bool),
    Cells(Vec<(TableField, Range<usize>)>, Range<usize>, bool, bool),
}

pub(super) fn answer(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &str,
) -> Result<Option<Generation<Vec<Claim>>>, AnswerError> {
    check_active(context.cancel)?;
    if !sources
        .passages
        .iter()
        .any(|p| p.location.part().page().is_some())
    {
        return Ok(None);
    }
    let (text, _) = crate::text_index::answer_query(question, super::MAX_QUESTION_BYTES)?;
    let question = Question::new(&text);
    if let Some(request) = extremum::Request::parse(&text, &question) {
        return Ok(Some(extremum::answer(
            sources, context, &question, &request,
        )?));
    }
    if !question.named_lookups()
        && !question.listing
        && !question.value
        && question.difference.is_none()
    {
        return Ok(None);
    }
    if question.operation && question.difference.is_none() {
        if ["why", "为何"].iter().any(|cue| has(&question.words, cue)) {
            return Ok(None);
        }
        return Ok(question.table.then_some(Generation::InsufficientEvidence));
    }
    let has_table_evidence = sources
        .passages
        .iter()
        .any(|passage| passage.location.part().table_index().is_some());
    if let Some(request) = &question.difference {
        let numbers = question.table_numbers();
        if numbers.len() > 1 {
            let [(left, left_span), (right, right_span)] = numbers.as_slice() else {
                return Ok(Some(Generation::InsufficientEvidence));
            };
            let Some(reversed) = request.order(
                std::slice::from_ref(left_span),
                std::slice::from_ref(right_span),
            ) else {
                return Ok(Some(Generation::InsufficientEvidence));
            };
            let pair = if reversed {
                [*right, *left]
            } else {
                [*left, *right]
            };
            return Ok(Some(across_tables(
                sources, context, &question, request, pair,
            )?));
        }
        if has_table_evidence && numbers.is_empty() && question.version_mentions.is_empty() {
            let mut pdfs = sources
                .passages
                .iter()
                .map(|passage| &passage.location)
                .filter(|location| location.part().page().is_some());
            if let Some(first) = pdfs.next()
                && pdfs.any(|other| !same_pdf(first, other))
            {
                return Ok(Some(Generation::InsufficientEvidence));
            }
        }
    }
    let mut result = None;
    let mut unresolved =
        question.named_lookups() || (question.difference.is_some() && has_table_evidence);
    let unqualified_row_list = question.listing
        && question.number.is_some()
        && question.base_coverage().iter().all(|covered| *covered);
    let mut named_table = None;
    for passage in &sources.passages {
        if passage.location.part().table_index().is_none()
            || !question.matches_version(passage.location.relative_path())
        {
            continue;
        }
        let located = context
            .index
            .read_located_table(
                context.store,
                context.space,
                &passage.location,
                context.cancel,
            )?
            .table;
        let table = located.view;
        let part = passage.location.part().byte_range();
        if table.text.get(part.clone()) != Some(passage.text()) {
            return Err(AnswerError::CitationExpired);
        }
        if question.number.is_some_and(|number| number != table.number) {
            continue;
        }
        if unqualified_row_list {
            let key = (
                passage.location.root_path(),
                passage.location.relative_path(),
                passage.location.part().page(),
                passage.location.part().table_index(),
            );
            if named_table.is_some_and(|previous| previous != key) {
                return Ok(Some(Generation::InsufficientEvidence));
            }
            named_table = Some(key);
        }
        let extension = located.caption.as_ref().map(|(_, text)| text.as_str());
        let (mut claims, used_extension) = match lookup(&question, &table, &part, extension) {
            Lookup::NotApplicable => continue,
            Lookup::Unresolved => {
                unresolved = true;
                continue;
            }
            Lookup::Labels(labels, extended) => (
                labels
                    .into_iter()
                    .map(|label| {
                        Ok(Claim {
                            citations: vec![cite(passage, &part, label)?],
                            table_field: None,
                            table_calculation: None,
                            focus: None,
                            table_selection: None,
                            measurement_comparison: None,
                            table_inventory: None,
                        })
                    })
                    .collect::<Result<Vec<_>, AnswerError>>()?,
                extended,
            ),
            Lookup::Cells(cells, header, extended, calculate) => {
                let header = cite(passage, &part, header)?;
                if let Some(request) = question.difference.as_ref().filter(|_| calculate) {
                    let [(left_field, left), (right_field, right)] = cells.as_slice() else {
                        unresolved = true;
                        continue;
                    };
                    let Some(scope_for_measure) =
                        same_measure(left_field, right_field, &table, extension)
                    else {
                        unresolved = true;
                        continue;
                    };
                    let left = cite(passage, &part, left.clone())?;
                    let right = cite(passage, &part, right.clone())?;
                    let operands = [
                        TableOperand {
                            table: table.number,
                            field: left_field.clone(),
                            value: left.quote().to_owned(),
                        },
                        TableOperand {
                            table: table.number,
                            field: right_field.clone(),
                            value: right.quote().to_owned(),
                        },
                    ];
                    let Some(calculation) = calculation(request, operands) else {
                        unresolved = true;
                        continue;
                    };
                    (
                        vec![Claim {
                            table_calculation: Some(calculation),
                            citations: vec![left, right, header],
                            table_field: None,
                            focus: None,
                            table_selection: None,
                            measurement_comparison: None,
                            table_inventory: None,
                        }],
                        extended || scope_for_measure,
                    )
                } else {
                    (
                        cells
                            .into_iter()
                            .map(|(field, cell)| {
                                let mut citations =
                                    vec![cite(passage, &part, cell)?, header.clone()];
                                citations.extend(cite_row_group(&table, &field, passage, &part)?);
                                Ok(Claim {
                                    citations,
                                    table_field: Some(field),
                                    table_calculation: None,
                                    focus: None,
                                    table_selection: None,
                                    measurement_comparison: None,
                                    table_inventory: None,
                                })
                            })
                            .collect::<Result<Vec<_>, AnswerError>>()?,
                        extended,
                    )
                }
            }
        };
        if used_extension {
            claims
                .first_mut()
                .ok_or(AnswerError::InvalidAnswer)?
                .citations
                .push(caption_citation(context, located.caption)?);
        }
        if result.is_some() {
            // A printed table number is local to a PDF. Two eligible tables
            // do not establish that their metrics belong to the same scope.
            return Ok(Some(Generation::InsufficientEvidence));
        }
        result = Some(Generation::Ready(claims));
    }
    check_active(context.cancel)?;
    Ok(result.or_else(|| unresolved.then_some(Generation::InsufficientEvidence)))
}

fn metrics(words: &[String]) -> Vec<&'static str> {
    METRICS
        .iter()
        .copied()
        .filter(|metric| has(words, metric) || (*metric == "rate" && has(words, "rates")))
        .collect()
}

fn same_measure(
    left: &TableField,
    right: &TableField,
    table: &TableText,
    extension: Option<&str>,
) -> Option<bool> {
    let left = tokens(&left.column);
    let right = tokens(&right.column);
    // One column shares its measurement across rows. Explicit grouped
    // columns can also reuse the very same printed measurement label.
    let same_leaf = left.last() == right.last()
        && left
            .last()
            .is_some_and(|leaf| matches!(leaf.as_str(), "p" | "r" | "f" | "f1"));
    let left_metrics = metrics(&left);
    let right_metrics = metrics(&right);
    if left == right || same_leaf || (!left_metrics.is_empty() && left_metrics == right_metrics) {
        return Some(false);
    }
    if !left_metrics.is_empty() || !right_metrics.is_empty() {
        return None;
    }
    // Separate model columns may share a single named measurement in the
    // table caption. Never infer a common scale merely from decimal values.
    let caption = tokens(table.text.lines().next().unwrap_or_default());
    let base = metrics(&caption);
    let extra = extension
        .map(caption_terms)
        .map(|words| metrics(&words))
        .unwrap_or_default();
    match (base.as_slice(), extra.as_slice()) {
        ([_], []) => Some(false),
        ([first], [second]) if first == second => Some(false),
        ([], [_]) => Some(true),
        _ => None,
    }
}

fn calculation(
    request: &difference::Request,
    operands: [TableOperand; 2],
) -> Option<TableCalculation> {
    let (result, unit) = request.compute(&operands[0].value, &operands[1].value)?;
    Some(TableCalculation {
        operation: request.operation,
        operands,
        result,
        unit,
    })
}

fn same_pdf(first: &super::EvidenceLocator, other: &super::EvidenceLocator) -> bool {
    first.root_path() == other.root_path()
        && first.relative_path() == other.relative_path()
        && first.version_key() == other.version_key()
}

fn across_tables(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &Question,
    request: &difference::Request,
    numbers: [u32; 2],
) -> Result<Generation<Vec<Claim>>, AnswerError> {
    let mut pdfs = sources
        .passages
        .iter()
        .map(|passage| &passage.location)
        .filter(|location| {
            location.part().page().is_some() && question.matches_version(location.relative_path())
        });
    let Some(location) = pdfs.next() else {
        return Ok(Generation::InsufficientEvidence);
    };
    if pdfs.any(|other| !same_pdf(location, other)) {
        return Ok(Generation::InsufficientEvidence);
    }
    let Some([left, right]) = context.index.read_named_table_pair(
        context.store,
        context.space,
        location,
        numbers,
        context.cancel,
    )?
    else {
        return Ok(Generation::InsufficientEvidence);
    };
    let requested = metrics(&question.words);
    let [metric] = requested.as_slice() else {
        return Ok(Generation::InsufficientEvidence);
    };
    let metric = *metric;
    let mut witnesses = Vec::new();
    let mut scopes = Vec::new();
    let mut operands = Vec::new();
    for named in [left, right] {
        let part = named.location.part().byte_range();
        let view = named.table.view;
        let extension = named.table.caption.as_ref().map(|(_, text)| text.as_str());
        let Lookup::Cells(mut cells, header, extended, _) =
            lookup(question, &view, &part, extension)
        else {
            return Ok(Generation::InsufficientEvidence);
        };
        let Some((field, cell)) = cells.pop() else {
            return Ok(Generation::InsufficientEvidence);
        };
        if !cells.is_empty() {
            return Ok(Generation::InsufficientEvidence);
        }
        let column_metrics = metrics(&tokens(&field.column));
        let caption = view.text.lines().next().unwrap_or_default();
        let mut caption_metrics = metrics(&caption_terms(caption));
        if let Some(extension) = extension {
            caption_metrics.extend(metrics(&caption_terms(extension)));
            caption_metrics.sort_unstable();
            caption_metrics.dedup();
        }
        let needs_extension = column_metrics.is_empty()
            && caption_metrics == [metric]
            && !has(&caption_terms(caption), metric);
        if column_metrics != [metric] && !(column_metrics.is_empty() && caption_metrics == [metric])
        {
            return Ok(Generation::InsufficientEvidence);
        }
        let passage = VerifiedPassage {
            location: named.location,
            text: view.text,
        };
        let cell = cite(&passage, &part, cell)?;
        operands.push(TableOperand {
            table: view.number,
            field,
            value: cell.quote().to_owned(),
        });
        witnesses.push(cell);
        scopes.push(cite(&passage, &part, header)?);
        if extended || needs_extension {
            scopes.push(caption_citation(context, named.table.caption)?);
        }
    }
    let [left, right]: [TableOperand; 2] = operands
        .try_into()
        .map_err(|_| AnswerError::InvalidAnswer)?;
    // A reused column label like FR or Score is not a common unit of
    // measurement. Require a metric named by the user and fully witnessed by
    // each bound table, along with the same row and column labels.
    if tokens(&left.field.row) != tokens(&right.field.row)
        || left.field.column.contains('%') != right.field.column.contains('%')
        || tokens(&left.field.column) != tokens(&right.field.column)
    {
        return Ok(Generation::InsufficientEvidence);
    }
    let Some(calculation) = calculation(request, [left, right]) else {
        return Ok(Generation::InsufficientEvidence);
    };
    witnesses.extend(scopes);
    // This operation obtained two additional source ranges outside the
    // prepared excerpts. Check those exact ranges before displaying a result.
    for citation in &witnesses {
        citation.read(context.index, context.store, context.space, context.cancel)?;
    }
    Ok(Generation::Ready(vec![Claim {
        citations: witnesses,
        table_field: None,
        table_calculation: Some(calculation),
        focus: None,
        table_selection: None,
        measurement_comparison: None,
        table_inventory: None,
    }]))
}

fn caption_citation(
    context: &EvidenceContext<'_>,
    caption: Option<(super::EvidenceLocator, String)>,
) -> Result<super::Citation, AnswerError> {
    let (location, text) = caption.ok_or(AnswerError::InvalidAnswer)?;
    if context.index.read_located_evidence(
        context.store,
        context.space,
        &location,
        context.cancel,
    )? != text
    {
        return Err(AnswerError::CitationExpired);
    }
    let witness = VerifiedPassage { location, text };
    witness.cite_range(0..witness.text().len())
}

fn cite(
    passage: &VerifiedPassage,
    part: &Range<usize>,
    range: Range<usize>,
) -> Result<super::Citation, AnswerError> {
    let start = range
        .start
        .checked_sub(part.start)
        .ok_or(AnswerError::InvalidAnswer)?;
    let end = range
        .end
        .checked_sub(part.start)
        .ok_or(AnswerError::InvalidAnswer)?;
    passage.cite_range(start..end)
}

fn lookup(
    question: &Question,
    table: &TableText,
    part: &Range<usize>,
    extension: Option<&str>,
) -> Lookup {
    let Some(grid) = &table.grid else {
        return Lookup::NotApplicable;
    };
    if grid.headers.len() < 2 || grid.rows.is_empty() {
        return Lookup::NotApplicable;
    }
    let first = &grid.headers[0];
    let mut label_words = vec!["row", "rows", "label", "labels", "name", "names"];
    for name in first {
        match name.to_ascii_lowercase().as_str() {
            "algorithm" => label_words.extend([
                "algorithm",
                "algorithms",
                "method",
                "methods",
                "算法",
                "方法",
            ]),
            "classifier" => label_words.extend([
                "classifier",
                "classifiers",
                "method",
                "methods",
                "分类器",
                "方法",
            ]),
            "language" => label_words.extend(["language", "languages", "语言"]),
            "model" => label_words.extend(["model", "models", "模型"]),
            _ => {}
        }
    }
    let enumeration =
        question.listing && label_words.iter().any(|label| has(&question.words, label));
    if enumeration && question.difference.is_none() {
        let mut covered = question.base_coverage();
        for word in label_words {
            mark(&mut covered, &matches(&question.words, &tokens(word)));
        }
        for label in first {
            mark(&mut covered, &question.label_hits(label));
            mark(
                &mut covered,
                &matches(&question.words, &tokens(&format!("{label}s"))),
            );
        }
        if let Some(extended) = question.matches_caption_scope(&covered, table, extension) {
            return enumerate(table, grid, part, extended);
        }
    }

    if !grid.numeric_headers_unambiguous {
        return Lookup::NotApplicable;
    }
    let Ok(group) = physical_group(question, table, grid) else {
        return Lookup::Unresolved;
    };
    let (mut row_matches, mut column_matches) = bindings(question, table, grid);
    if let Some(group) = &group {
        row_matches.retain(|row| group.group.rows.contains(&row.index));
    }
    if row_matches.is_empty() || column_matches.is_empty() {
        return Lookup::NotApplicable;
    }
    if !distinct_bindings(&row_matches) {
        return Lookup::Unresolved;
    }
    let request = question.difference.as_ref().filter(|request| {
        !matches!(column_matches.as_slice(), [column] if request.is_header_label(&question.words, &column.hits))
    });
    if request.is_some() && !grid.row_groups.is_empty() {
        return Lookup::Unresolved;
    }
    if let Some(request) = request
        && question.table_numbers().len() < 2
    {
        let axis = if row_matches.len() == 2 && column_matches.len() == 1 {
            &mut row_matches
        } else if column_matches.len() == 2 && row_matches.len() == 1 {
            &mut column_matches
        } else {
            return Lookup::Unresolved;
        };
        let Some(reversed) = request.order(&axis[0].hits, &axis[1].hits) else {
            return Lookup::Unresolved;
        };
        if reversed {
            axis.swap(0, 1);
        }
    }
    if (row_matches.len() > 1 && column_matches.len() > 1)
        || row_matches.len() * column_matches.len() > MAX_CELLS
        || axes_overlap(&row_matches, &column_matches)
    {
        return Lookup::Unresolved;
    }
    let mut covered = question.base_coverage();
    if let Some(group) = &group {
        mark(&mut covered, &group.hits);
    }
    cover_bound_labels(
        question,
        table,
        grid,
        &row_matches,
        &column_matches,
        &mut covered,
    );
    let Some(extended) = question.matches_caption_scope(&covered, table, extension) else {
        return Lookup::Unresolved;
    };
    let Some(header) = table_header(table, grid) else {
        return Lookup::Unresolved;
    };
    if part.start != 0 || !in_part(&header, part) {
        return Lookup::Unresolved;
    }
    let mut cells = Vec::new();
    for row in &row_matches {
        for column in &column_matches {
            let Some((field, range)) = bound_cell(table, grid, row.index, column.index) else {
                return Lookup::Unresolved;
            };
            let group_range = grid
                .row_groups
                .iter()
                .find(|group| group.rows.contains(&row.index));
            if !in_part(&range, part)
                || group_range.is_some_and(|group| !in_part(&group.label, part))
                || !table.text.get(range.clone()).is_some_and(valid_cell)
            {
                return Lookup::Unresolved;
            }
            cells.push((field, range));
        }
    }
    Lookup::Cells(cells, header, extended, request.is_some())
}

fn bindings(
    question: &Question,
    table: &TableText,
    grid: &TableGrid,
) -> (Vec<Binding>, Vec<Binding>) {
    let mut row_matches: Vec<_> = grid
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let range = row.first()?.as_ref()?;
            let label = table.text.get(range.clone())?;
            let hits = question.row_hits(label);
            (!hits.is_empty()).then_some(Binding { index, hits })
        })
        .collect();
    let mut column_matches: Vec<_> = grid
        .headers
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(index, header)| {
            if header.is_empty() {
                return None;
            }
            let parts: Vec<_> = header
                .iter()
                .map(|name| question.label_hits(name))
                .collect();
            if parts.iter().any(Vec::is_empty) {
                return None;
            }
            Some(Binding {
                index,
                hits: parts.into_iter().flatten().collect(),
            })
        })
        .collect();
    remove_nested(&mut row_matches);
    remove_nested(&mut column_matches);
    (row_matches, column_matches)
}

fn distinct_bindings(bindings: &[Binding]) -> bool {
    bindings.iter().all(|binding| {
        binding.hits.iter().any(|hit| {
            bindings
                .iter()
                .all(|other| binding.index == other.index || !other.hits.contains(hit))
        })
    })
}

fn axes_overlap(rows: &[Binding], columns: &[Binding]) -> bool {
    rows.iter().any(|row| {
        columns.iter().any(|col| {
            row.hits
                .iter()
                .all(|r| col.hits.iter().all(|c| r.start < c.end && c.start < r.end))
        })
    })
}

fn cover_bound_labels(
    question: &Question,
    table: &TableText,
    grid: &TableGrid,
    rows: &[Binding],
    columns: &[Binding],
    covered: &mut [bool],
) {
    for binding in rows.iter().chain(columns) {
        mark(covered, &binding.hits);
    }
    let caption = tokens(table.text.lines().next().unwrap_or_default());
    if has(&caption, "classification") {
        for column in columns {
            let [group, leaf] = grid.headers[column.index].as_slice() else {
                continue;
            };
            let term = match leaf.as_str() {
                "P" => "precision P",
                "R" => "recall R",
                _ => continue,
            };
            if ["P", "R", "F"].iter().all(|leaf| {
                grid.headers.iter().any(|header| {
                    matches!(header.as_slice(), [candidate, name] if candidate == group && name == leaf)
                })
            }) {
                mark(covered, &matches(&question.words, &tokens(term)));
            }
        }
    }
}

struct PhysicalGroup<'a> {
    group: &'a TableRowGroup,
    hits: Vec<Range<usize>>,
}

fn physical_group<'a>(
    question: &Question,
    table: &TableText,
    grid: &'a TableGrid,
) -> Result<Option<PhysicalGroup<'a>>, ()> {
    if grid.row_groups.is_empty() {
        return Ok(None);
    }
    if !table.row_extent_complete {
        return Err(());
    }
    let mut matched = None;
    for group in &grid.row_groups {
        let label = table.text.get(group.label.clone()).ok_or(())?;
        let hits = question.label_hits(label);
        if !hits.is_empty() {
            if matched.is_some() {
                return Err(());
            }
            matched = Some(PhysicalGroup { group, hits });
        }
    }
    let first = grid.row_groups.first().ok_or(())?;
    let facet = tokens(table.text.get(first.label.clone()).ok_or(())?);
    let facet = facet.first().ok_or(())?;
    for (at, pair) in question.words.windows(2).enumerate() {
        if pair[0] == *facet
            && pair[1].parse::<u32>().is_ok()
            && !matched
                .as_ref()
                .is_some_and(|group| group.hits.contains(&(at..at + 2)))
        {
            return Err(());
        }
    }
    Ok(matched)
}

fn cite_row_group(
    table: &TableText,
    field: &TableField,
    passage: &VerifiedPassage,
    part: &Range<usize>,
) -> Result<Option<super::Citation>, AnswerError> {
    let Some(label) = &field.row_group else {
        return Ok(None);
    };
    let group = table
        .grid
        .as_ref()
        .and_then(|grid| {
            grid.row_groups
                .iter()
                .find(|group| table.text.get(group.label.clone()) == Some(label))
        })
        .ok_or(AnswerError::InvalidAnswer)?;
    cite(passage, part, group.label.clone()).map(Some)
}

fn table_header(table: &TableText, grid: &TableGrid) -> Option<Range<usize>> {
    let row = grid.rows.first()?.iter().flatten().next()?.start;
    let end = grid
        .row_groups
        .first()
        .map_or(row, |group| group.label.start);
    let header = table.text.get(..end)?.trim_end();
    Some(0..header.len())
}

fn bound_cell(
    table: &TableText,
    grid: &TableGrid,
    row: usize,
    column: usize,
) -> Option<(TableField, Range<usize>)> {
    let data = grid.rows.get(row)?;
    let label = table.text.get(data.first()?.as_ref()?.clone())?;
    let value = data.get(column)?.as_ref()?.clone();
    let row_group = match grid
        .row_groups
        .iter()
        .find(|group| group.rows.contains(&row))
    {
        Some(group) => Some(table.text.get(group.label.clone())?.to_owned()),
        None => None,
    };
    Some((
        TableField {
            row: label.to_owned(),
            column: grid.headers.get(column)?.join(" "),
            row_group,
        },
        value,
    ))
}

fn enumerate(table: &TableText, grid: &TableGrid, part: &Range<usize>, extended: bool) -> Lookup {
    if *part != (0..table.text.len()) || grid.rows.len() > MAX_LABELS {
        return Lookup::Unresolved;
    }
    let mut seen = HashSet::new();
    let mut labels = Vec::new();
    for row in &grid.rows {
        let Some(range) = row
            .first()
            .and_then(Option::as_ref)
            .filter(|span| in_part(span, part))
        else {
            return Lookup::Unresolved;
        };
        let Some(label) = table
            .text
            .get(range.clone())
            .filter(|label| !label.trim().is_empty())
        else {
            return Lookup::Unresolved;
        };
        if seen.insert(label) {
            labels.push(range.clone());
        }
    }
    Lookup::Labels(labels, extended)
}

fn in_part(range: &Range<usize>, part: &Range<usize>) -> bool {
    range.start >= part.start
        && range.end <= part.end
        && (1..=super::MAX_QUOTE_BYTES).contains(&range.len())
}

fn valid_cell(value: &str) -> bool {
    matches!(value.trim(), "N/A" | "n/a" | "NA" | "na")
        || (value.bytes().any(|byte| byte.is_ascii_digit())
            && value
                .chars()
                .all(|ch| ch.is_ascii_digit() || ".,−+-%MmKk".contains(ch)))
}

fn mark(covered: &mut [bool], ranges: &[Range<usize>]) {
    for span in ranges {
        covered[span.clone()].fill(true);
    }
}

fn has(words: &[String], phrase: &str) -> bool {
    has_tokens(words, &tokens(phrase))
}

fn has_tokens(words: &[String], phrase: &[String]) -> bool {
    !phrase.is_empty() && words.windows(phrase.len()).any(|window| window == phrase)
}

fn matches(words: &[String], phrase: &[String]) -> Vec<Range<usize>> {
    if phrase.is_empty() {
        return Vec::new();
    }
    words
        .windows(phrase.len())
        .enumerate()
        .filter_map(|(start, window)| (window == phrase).then_some(start..start + phrase.len()))
        .collect()
}

fn tokens(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut token = String::new();
    for ch in text.chars().flat_map(char::to_lowercase) {
        let han = ('\u{3400}'..='\u{9fff}').contains(&ch);
        if han || !ch.is_alphanumeric() {
            if !token.is_empty() {
                result.push(std::mem::take(&mut token));
            }
            if han {
                result.push(ch.to_string());
            }
        } else {
            token.push(ch);
        }
    }
    if !token.is_empty() {
        result.push(token);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_pdf::PdfRect;

    fn fixture(grouped: bool) -> TableText {
        let text = "Table 3: Baseline macro F1 scores in the cross-lingual setting.\nModel       DE    FR    IT\nM-BERT      76.6  76.6  70.2\nfastText    69.9  71.2  53.7";
        let mut base = 0;
        let mut rows = Vec::new();
        for (index, line) in text.split_inclusive('\n').enumerate() {
            if index >= 2 {
                let mut offset = 0;
                rows.push(
                    line.split_whitespace()
                        .map(|value| {
                            let start = offset + line[offset..].find(value).unwrap();
                            offset = start + value.len();
                            Some(base + start..base + offset)
                        })
                        .collect(),
                );
            }
            base += line.len();
        }
        TableText {
            row_extent_complete: false,
            part_row_extent_complete: false,
            number: 3,
            text: text.to_owned(),
            bounds: PdfRect {
                x_min: 20.,
                y_min: 30.,
                x_max: 280.,
                y_max: 100.,
            },
            grid: Some(TableGrid {
                headers: ["Model", "DE", "FR", "IT"]
                    .map(|label| vec![label.to_owned()])
                    .to_vec(),
                rows,
                row_groups: Vec::new(),
                numeric_headers_unambiguous: !grouped,
            }),
        }
    }

    #[test]
    fn uses_the_exact_value_offset_for_repeated_numbers_and_visible_column_labels() {
        let table = fixture(false);
        for text in [
            "In Table 3, what is the French macro F1 score for M-BERT?",
            "What is the FR score for M-BERT in the cross-lingual setting of Table 3?",
            "表3中M-BERT的法语得分是多少？",
        ] {
            let result = lookup(&Question::new(text), &table, &(0..table.text.len()), None);
            let Lookup::Cells(cells, headers, false, false) = result else {
                panic!("unbound question {text}");
            };
            assert_eq!(cells.len(), 1);
            let (field, value) = &cells[0];
            assert_eq!(
                (&*field.row, &*field.column, &table.text[value.clone()]),
                ("M-BERT", "FR", "76.6")
            );
            assert_eq!(
                *value,
                table.grid.as_ref().unwrap().rows[0][2].clone().unwrap()
            );
            assert!(table.text[headers].ends_with("DE    FR    IT"));
        }
    }

    #[test]
    fn declines_unbound_metrics_context_and_grouped_headers() {
        let table = fixture(false);
        for text in [
            "In Table 3, what is the Spanish score for M-BERT?",
            "In Table 3, what is the French median score for M-BERT?",
            "In Table 3, what is the French cross-target score for M-BERT?",
            "In Table 3, what is the French weighted-average F1 score for M-BERT?",
        ] {
            assert!(
                !matches!(
                    lookup(&Question::new(text), &table, &(0..table.text.len()), None),
                    Lookup::Cells(..)
                ),
                "{text}"
            );
        }
        let question = Question::new("What is the French score for M-BERT in Table 3?");
        let grouped = fixture(true);
        assert!(!matches!(
            lookup(&question, &grouped, &(0..grouped.text.len()), None),
            Lookup::Cells(..)
        ));
    }

    #[test]
    fn binds_both_named_columns_without_crossing_multiple_row_and_column_requests() {
        let table = fixture(false);
        let part = 0..table.text.len();
        let question =
            Question::new("What are the French and Italian scores for M-BERT in Table 3?");
        let Lookup::Cells(cells, _, false, false) = lookup(&question, &table, &part, None) else {
            panic!("both requested columns belong to the same exact row");
        };
        assert_eq!(
            cells
                .iter()
                .map(|(field, value)| (&*field.row, &*field.column, &table.text[value.clone()]))
                .collect::<Vec<_>>(),
            [("M-BERT", "FR", "76.6"), ("M-BERT", "IT", "70.2")]
        );
        let multiple = Question::new(
            "What are the French and Italian scores for M-BERT and fastText in Table 3?",
        );
        assert!(matches!(
            lookup(&multiple, &table, &part, None),
            Lookup::Unresolved
        ));
    }

    #[test]
    fn exact_caption_extension_supplies_a_citable_qualifier() {
        let table = fixture(false);
        let part = 0..table.text.len();
        let question =
            Question::new("In Table 3, what is the French macro-average F1 score for M-BERT?");
        assert!(matches!(
            lookup(&question, &table, &part, None),
            Lookup::Unresolved
        ));
        assert!(matches!(
            lookup(
                &question,
                &table,
                &part,
                Some("The scores are reported as the macro-average of the F1-scores.")
            ),
            Lookup::Cells(_, _, true, false)
        ));
        assert!(matches!(
            lookup(
                &question,
                &table,
                &part,
                Some("The scores are reported as the micro-average of the F1-scores.")
            ),
            Lookup::Unresolved
        ));
        let scoped = Question::new(
            "What cross-lingual macro-average F1 score does M-BERT have for French in Table 3?",
        );
        assert!(matches!(
            lookup(
                &scoped,
                &table,
                &part,
                Some("The scores are macro-averaged F 1 scores.")
            ),
            Lookup::Cells(_, _, true, false)
        ));
        let unrelated = Question::new(
            "What cross-target macro-average F1 score does M-BERT have for French in Table 3?",
        );
        assert!(matches!(
            lookup(
                &unrelated,
                &table,
                &part,
                Some("The scores are macro-averaged F1-scores.")
            ),
            Lookup::Unresolved
        ));
    }

    #[test]
    fn enumerates_only_all_visible_labels_and_rejects_a_truncated_passage() {
        let table = fixture(true);
        let question = Question::new("Which models are listed as rows of Table 3?");
        let Lookup::Labels(labels, false) = lookup(&question, &table, &(0..table.text.len()), None)
        else {
            panic!("expected complete visible labels");
        };
        assert_eq!(
            labels
                .into_iter()
                .map(|range| &table.text[range])
                .collect::<Vec<_>>(),
            ["M-BERT", "fastText"]
        );
        assert!(matches!(
            lookup(&question, &table, &(0..table.text.len() - 3), None),
            Lookup::Unresolved
        ));
    }
}
