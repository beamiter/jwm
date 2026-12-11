//! Model-free inventory of a category in a physically verified PDF table.

use serde::Serialize;

use crate::semantic_index::CategoryLookup;

use super::{
    AnswerError, Claim, EvidenceContext, Generation, PreparedSources, VerifiedPassage, rerank,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableInventory {
    pub table: u32,
    pub category: String,
    pub column: String,
    pub entries: Vec<InventoryEntry>,
    pub show_attributes: bool,
    pub pages: Vec<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct InventoryEntry {
    pub name: String,
    pub kind: String,
    pub description: String,
}

struct Request {
    category: String,
    table: Option<u32>,
    current: bool,
    show_attributes: bool,
    report: Option<String>,
    expected_rows: Option<usize>,
}

impl Request {
    fn parse(question: &str) -> Option<Self> {
        let folded = question.to_lowercase();
        if let Some((prefix, category)) = folded.split_once("哪些") {
            let category = category.trim_end_matches(['？', '?']);
            if category.is_empty()
                || !category.ends_with("特征")
                || category.contains("最高")
                || category.contains("最低")
            {
                return None;
            }
            let (table, scope) = if let Some(table) = prefix.strip_prefix('表') {
                let raw = table.trim_start();
                let digits = raw.bytes().take_while(u8::is_ascii_digit).count();
                (Some(raw[..digits].parse::<u32>().ok()?), &raw[digits..])
            } else {
                (None, prefix)
            };
            if !matches!(
                scope.trim(),
                "" | "中的" | "列出" | "列出了当前分类器的" | "列出当前分类器的"
            ) {
                return None;
            }
            return Some(Self {
                category: category.to_owned(),
                table,
                current: scope.contains("当前"),
                show_attributes: false,
                report: None,
                expected_rows: None,
            });
        }
        let terms = folded
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        let (verb, words) = terms.split_first()?;
        if !matches!(*verb, "what" | "which" | "list") {
            return None;
        }
        let offset = usize::from(
            words
                .first()
                .is_some_and(|word| matches!(*word, "all" | "every" | "the")),
        );
        let words = &words[offset..];
        let expected_rows = words.first().and_then(|word| {
            word.parse::<usize>().ok().or_else(|| {
                [
                    "one",
                    "two",
                    "three",
                    "four",
                    "five",
                    "six",
                    "seven",
                    "eight",
                    "nine",
                    "ten",
                    "eleven",
                    "twelve",
                    "thirteen",
                    "fourteen",
                    "fifteen",
                    "sixteen",
                    "seventeen",
                    "eighteen",
                    "nineteen",
                    "twenty",
                ]
                .iter()
                .position(|cardinal| cardinal == word)
                .map(|i| i + 1)
            })
        });
        let words = &words[usize::from(expected_rows.is_some())..];
        let words = words.strip_prefix(&["distinct"]).unwrap_or(words);
        let shape = words.iter().position(|word| {
            matches!(
                *word,
                "feature" | "features" | "variable" | "variables" | "attribute" | "attributes"
            )
        })?;
        if !(1..=4).contains(&shape)
            || words[..shape].iter().any(|word| {
                matches!(
                    *word,
                    "other"
                        | "some"
                        | "main"
                        | "most"
                        | "more"
                        | "many"
                        | "highest"
                        | "lowest"
                        | "different"
                )
            })
        {
            return None;
        }
        let tail = &words[shape + 1..];
        let report = if tail.last() == Some(&"report") {
            tail.iter().rposition(|term| *term == "in").and_then(|at| {
                let title = tail[at + 1..tail.len() - 1]
                    .strip_prefix(&["the"])
                    .unwrap_or(&tail[at + 1..tail.len() - 1]);
                (1..=4)
                    .contains(&title.len())
                    .then(|| (at, title.join(" ")))
            })
        } else {
            None
        };
        let interval = report.as_ref().map_or(tail, |(at, _)| &tail[..*at]);
        if interval.iter().enumerate().any(|(index, word)| {
            !matches!(
                *word,
                "are"
                    | "were"
                    | "used"
                    | "listed"
                    | "reported"
                    | "in"
                    | "table"
                    | "for"
                    | "the"
                    | "this"
                    | "current"
                    | "classifier"
                    | "model"
                    | "with"
                    | "its"
                    | "their"
                    | "type"
                    | "types"
                    | "description"
                    | "descriptions"
                    | "and"
                    | "from"
                    | "complete"
                    | "continued"
                    | "across"
                    | "both"
                    | "parts"
                    | "according"
                    | "to"
            ) && !(index > 0 && tail[index - 1] == "table" && word.parse::<u32>().is_ok())
        }) {
            return None;
        }
        let mut tables = tail.windows(2).filter_map(|pair| {
            (pair[0] == "table")
                .then(|| pair[1].parse::<u32>().ok())
                .flatten()
        });
        let table = tables.next();
        if tables.next().is_some()
            || table.is_none() && !tail.iter().any(|word| matches!(*word, "used" | "listed"))
        {
            return None;
        }
        Some(Self {
            category: words[..=shape].join(" "),
            table,
            current: tail.contains(&"current"),
            show_attributes: tail
                .iter()
                .any(|word| matches!(*word, "type" | "types" | "description" | "descriptions")),
            report: report.map(|(_, name)| name),
            expected_rows,
        })
    }
}

pub(super) fn answer(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &str,
) -> Result<Option<Generation<Vec<Claim>>>, AnswerError> {
    let (text, _) = crate::text_index::answer_query(question, super::MAX_QUESTION_BYTES)?;
    let Some(request) = Request::parse(&text) else {
        return Ok(None);
    };
    let mut reviewed = Vec::<&crate::semantic_index::EvidenceLocator>::new();
    let mut found = None;
    let mut excluded = false;
    for source in sources.display_passages() {
        let location = source.location();
        if location.part().page().is_none()
            || reviewed
                .iter()
                .any(|old| rerank::same_document(old, location))
        {
            continue;
        }
        reviewed.push(location);
        match context.index.read_table_category(
            context.store,
            context.space,
            location,
            (
                &request.category,
                request.table,
                request.current,
                request.report.as_deref(),
            ),
            context.cancel,
        )? {
            CategoryLookup::Absent => {}
            CategoryLookup::Excluded => excluded = true,
            CategoryLookup::Unresolved => return Ok(Some(Generation::InsufficientEvidence)),
            CategoryLookup::Found {
                table,
                passages,
                pages,
            } => {
                if found.is_some()
                    || sources.fact_scope_unresolved
                    || sources.fact.as_ref().is_some_and(|fact| {
                        !rerank::same_document(
                            location,
                            sources.passages[fact.source as usize - 1].location(),
                        )
                    })
                {
                    return Ok(Some(Generation::InsufficientEvidence));
                }
                found = Some((table, passages, pages));
            }
        }
    }
    let Some((table, passages, pages)) = found else {
        return Ok(excluded.then_some(Generation::InsufficientEvidence));
    };
    if request
        .expected_rows
        .is_some_and(|rows| rows != table.rows.len())
    {
        return Ok(Some(Generation::InsufficientEvidence));
    }
    let citations = passages
        .into_iter()
        .map(|p| {
            let length = p.text.len();
            VerifiedPassage {
                location: p.location,
                text: p.text,
            }
            .cite_range(0..length)
        })
        .collect::<Result<Vec<_>, _>>()?;
    for citation in &citations {
        citation.read(context.index, context.store, context.space, context.cancel)?;
    }
    let inventory = TableInventory {
        table: table.number,
        category: table.category,
        column: table.column,
        entries: table
            .rows
            .into_iter()
            .map(|row| InventoryEntry {
                name: row.name,
                kind: row.kind,
                description: row.description,
            })
            .collect(),
        show_attributes: request.show_attributes,
        pages,
    };
    Ok(Some(Generation::Ready(vec![Claim {
        citations,
        focus: None,
        table_field: None,
        table_calculation: None,
        table_selection: None,
        measurement_comparison: None,
        table_inventory: Some(inventory),
    }])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_replace_named_or_numeric_question_scope() {
        let q = Request::parse(
            "Which lexical features are listed in Table 2 for the current classifier?",
        )
        .unwrap();
        assert_eq!(q.category, "lexical features");
        assert_eq!(q.table, Some(2));
        assert!(q.current);
        assert!(
            Request::parse("Which lexical features have the highest accuracy in Table 2?")
                .is_none()
        );
        assert!(
            Request::parse("Which lexical features are listed for the Sable classifier?").is_none()
        );
        let q = Request::parse("表1列出了当前分类器的哪些词汇特征？").unwrap();
        assert_eq!(q.category, "词汇特征");
        assert_eq!(q.table, Some(1));
    }
}
