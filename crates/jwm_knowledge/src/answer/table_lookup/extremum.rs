//! Select every extreme value within one verified measurement and scope.

use super::super::{
    Citation, EvidenceLocator, MAX_QUOTE_BYTES, TableExtremumKind, TableSelection,
    TableSelectionScope,
};
use super::{
    AnswerError, Binding, Claim, EvidenceContext, Generation, PreparedSources, Question,
    TableField, TableGrid, TableText, VerifiedPassage, axes_overlap, bindings, bound_cell,
    caption_terms, check_active, cite, cite_row_group, cover_bound_labels, distinct_bindings, has,
    in_part, mark, matches, metrics, physical_group, same_measure, same_pdf, table_header, tokens,
};
use std::{cmp::Ordering, collections::HashSet, ops::Range, path::Path};

mod multipart;

const OPERATIONS: &[(TableExtremumKind, &[&str])] = &[
    (
        TableExtremumKind::Maximum,
        &["maximum", "highest", "largest", "最大值", "最大", "最高"],
    ),
    (
        TableExtremumKind::Minimum,
        &["minimum", "lowest", "smallest", "最小值", "最小", "最低"],
    ),
];

pub(super) struct Request {
    operation: TableExtremumKind,
    marker: Range<usize>,
    percent: bool,
    file: Option<String>,
}

impl Request {
    pub fn parse(text: &str, question: &Question) -> Option<Self> {
        let mut files = text
            .split('"')
            .enumerate()
            .flat_map(|(index, segment)| {
                if index % 2 == 1 {
                    vec![segment]
                } else {
                    segment.split_whitespace().collect()
                }
            })
            .map(|term| {
                term.trim_matches(['\'', '(', ')', ',', ';', '?', '!', ':'])
                    .trim_end_matches('.')
            })
            .filter(|term| {
                Path::new(term)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            });
        let file = files.next().map(str::to_owned);
        if files.next().is_some()
            || question.table_numbers().len() > 1
            || (!question.table && file.is_none() && question.version_mentions.is_empty())
        {
            return None;
        }
        let mut markers = Vec::new();
        for &(operation, forms) in OPERATIONS {
            for form in forms {
                for span in matches(&question.words, &tokens(form)) {
                    if !markers.iter().any(|(_, prior): &(_, Range<usize>)| {
                        *prior != span && prior.start == span.start && prior.end > span.end
                    }) {
                        markers.push((operation, span));
                    }
                }
            }
        }
        let [(operation, marker)] = markers.as_slice() else {
            return None;
        };
        Some(Self {
            operation: *operation,
            marker: marker.clone(),
            percent: text.contains('%') || has(&question.words, "percentage"),
            file,
        })
    }

    fn cover(&self, question: &Question, scope: TableSelectionScope, covered: &mut [bool]) {
        covered[self.marker.clone()].fill(true);
        for syntax in [
            "find", "it", "its", "among", "between", "across", "over", "under", "this", "each of",
            "attain", "attains", "achieved", "had", "tied", "ties", "vs", "当中", "其中", "之间",
            "与", "并列",
        ] {
            mark(covered, &matches(&question.words, &tokens(syntax)));
        }
        if scope == TableSelectionScope::WholeColumn {
            mark(covered, &matches(&question.words, &tokens("all")));
        } else {
            mark(covered, &matches(&question.words, &tokens("supplied part")));
        }
        if question.number.is_none() {
            mark(covered, &matches(&question.words, &tokens("table")));
        }
        if let Some(file) = &self.file {
            mark(covered, &matches(&question.words, &tokens(file)));
        }
    }

    fn matches_source(&self, question: &Question, path: &Path) -> bool {
        question.matches_version(path)
            && self.file.as_ref().is_none_or(|file| {
                let actual = if file.contains('/') {
                    path.to_str()
                } else {
                    path.file_name().and_then(|name| name.to_str())
                };
                actual.is_some_and(|actual| actual.eq_ignore_ascii_case(file))
            })
    }
}

pub(super) fn answer(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &Question,
    request: &Request,
) -> Result<Generation<Vec<Claim>>, AnswerError> {
    if [
        "except",
        "excluding",
        "not",
        "top",
        "sum",
        "rank",
        "relative",
        "percentage points",
        "百分点",
        "除外",
    ]
    .iter()
    .any(|word| has(&question.words, word))
    {
        return Ok(Generation::InsufficientEvidence);
    }
    let mut seen = HashSet::new();
    let mut answer = None;
    for prepared in &sources.passages {
        check_active(context.cancel)?;
        let location = prepared.location();
        let Some(ordinal) = location.part().table_index() else {
            continue;
        };
        if !request.matches_source(question, location.relative_path())
            || !seen.insert((
                location.root_path(),
                location.relative_path(),
                location.version_key(),
                location.part().page(),
                ordinal,
            ))
        {
            continue;
        }
        let named = context.index.read_located_table(
            context.store,
            context.space,
            location,
            context.cancel,
        )?;
        let table = named.table.view;
        let extension = named.table.caption.as_ref().map(|(_, text)| text.as_str());
        if table.text.get(location.part().byte_range()) != Some(prepared.text()) {
            return Err(AnswerError::CitationExpired);
        }
        if question.number.is_some_and(|number| number != table.number) {
            continue;
        }
        let Some(proof) = select(question, request, &table, extension, 0) else {
            continue;
        };
        if !context.index.verify_table_scope(
            context.store,
            context.space,
            &named.location,
            table.number,
            proof.requires_complete_rows,
            context.cancel,
        )? {
            continue;
        }
        if answer.is_some() {
            return Ok(Generation::InsufficientEvidence);
        }
        if source_is_ambiguous(sources, context, question, request, location, table.number)? {
            return Ok(Generation::InsufficientEvidence);
        }
        let header = heading_range(&table, &named.location.part().byte_range())?;
        let passage = VerifiedPassage {
            location: named.location,
            text: table.text.clone(),
        };
        let part = passage.location.part().byte_range();
        let heading = cite(&passage, &part, header)?;
        let caption = if proof.caption_used {
            let (location, text) = named.table.caption.ok_or(AnswerError::InvalidAnswer)?;
            let witness = VerifiedPassage { location, text };
            Some(witness.cite_range(0..witness.text().len())?)
        } else {
            None
        };
        let claims = proof
            .winners
            .into_iter()
            .map(|(field, range)| {
                let mut citations = vec![cite(&passage, &part, range)?, heading.clone()];
                citations.extend(cite_row_group(&table, &field, &passage, &part)?);
                citations.extend(caption.iter().cloned());
                Ok(Claim {
                    citations,
                    table_field: Some(field),
                    table_calculation: None,
                    focus: None,
                    table_selection: Some(proof.selection.clone()),
                    measurement_comparison: None,
                    table_inventory: None,
                })
            })
            .collect::<Result<Vec<_>, AnswerError>>()?;
        answer = Some(claims);
    }
    check_active(context.cancel)?;
    match (answer, question.number) {
        (Some(claims), _) => Ok(Generation::Ready(claims)),
        (None, Some(number)) => multipart::answer(sources, context, question, request, number),
        (None, None) => Ok(Generation::InsufficientEvidence),
    }
}

fn source_is_ambiguous(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &Question,
    request: &Request,
    selected: &EvidenceLocator,
    number: u32,
) -> Result<bool, AnswerError> {
    // A retrieval hit in another PDF can hold the same numbered table,
    // even if that table was clipped or lacks a recoverable numeric grid.
    let mut checked = HashSet::new();
    for other in sources.passages.iter().map(VerifiedPassage::location) {
        if other.part().page().is_none()
            || same_pdf(selected, other)
            || !request.matches_source(question, other.relative_path())
            || !checked.insert((
                other.root_path(),
                other.relative_path(),
                other.version_key(),
            ))
        {
            continue;
        }
        if question.number.is_none()
            || context.index.could_contain_table(
                context.store,
                context.space,
                other,
                number,
                context.cancel,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn heading_range(table: &TableText, part: &Range<usize>) -> Result<Range<usize>, AnswerError> {
    let grid = table.grid.as_ref().ok_or(AnswerError::InvalidAnswer)?;
    table_header(table, grid)
        .filter(|header| in_part(header, part))
        .or_else(|| {
            let caption = table.text.lines().next()?;
            (caption.len() <= MAX_QUOTE_BYTES).then_some(0..caption.len())
        })
        .ok_or(AnswerError::InvalidAnswer)
}

struct SelectionProof {
    selection: TableSelection,
    winners: Vec<(TableField, Range<usize>)>,
    caption_used: bool,
    requires_complete_rows: bool,
}

fn select(
    question: &Question,
    request: &Request,
    table: &TableText,
    extension: Option<&str>,
    multipart_count: usize,
) -> Option<SelectionProof> {
    let grid = table
        .grid
        .as_ref()
        .filter(|grid| grid.numeric_headers_unambiguous)?;
    let physical = physical_group(question, table, grid).ok()?;
    let (mut rows, columns) = bindings(question, table, grid);
    if let Some(group) = &physical {
        rows.retain(|row| group.group.rows.contains(&row.index));
    }
    let arithmetic = ["difference", "minus", "subtract", "差值", "减去"]
        .iter()
        .any(|cue| has(&question.words, cue));
    if arithmetic && !question.difference.as_ref().is_some_and(|request| {
        matches!(columns.as_slice(), [column] if request.is_header_label(&question.words, &column.hits))
    }) {
        return None;
    }
    if !distinct_bindings(&rows) || !distinct_bindings(&columns) || axes_overlap(&rows, &columns) {
        return None;
    }
    let paths: Vec<_> = columns
        .iter()
        .map(|column| &grid.headers[column.index])
        .collect();
    if let [first, _, ..] = paths.as_slice() {
        // Grouped labels can independently name the same leaf measure.
        // Flat labels such as "Latency (s)" and "Latency (ms)" cannot.
        let shared_leaf = first.last().is_some_and(|leaf| {
            (!metrics(&tokens(leaf)).is_empty() || matches!(leaf.as_str(), "P" | "R" | "F"))
                && paths
                    .iter()
                    .all(|path| path.len() > 1 && path.last() == Some(leaf))
        });
        if !shared_leaf
            && paths.iter().any(|path| {
                path.iter()
                    .any(|label| !metrics(&tokens(label)).is_empty() || label.contains('%'))
            })
        {
            return None;
        }
    }
    let caption = table.text.lines().next().unwrap_or_default();
    let mut measures = metrics(&caption_terms(caption));
    measures.extend(metrics(&caption_terms(extension.unwrap_or_default())));
    measures.sort_unstable();
    measures.dedup();
    if measures.len() > 1
        && !metrics(&question.words).is_empty()
        && paths
            .iter()
            .any(|path| path.iter().all(|label| metrics(&tokens(label)).is_empty()))
    {
        return None;
    }
    let named = ["between", "among", "or", "vs", "之间", "当中"]
        .iter()
        .any(|cue| has(&question.words, cue))
        || joined_options(&question.words, &rows)
        || joined_options(&question.words, &columns);
    let group = if rows.is_empty() && columns.len() == 1 && table.row_extent_complete {
        physical
            .as_ref()
            .map(|group| (group.group.rows.clone().collect(), group.hits.clone()))
            .or_else(|| row_group_scope(question, table, grid))
    } else {
        None
    };
    let scope = match (rows.len(), columns.len()) {
        (0, 1) if group.is_some() => TableSelectionScope::NamedValues,
        (0, 1) if !named && table.row_extent_complete => TableSelectionScope::WholeColumn,
        (2.., 1) | (1, 2..) if named => TableSelectionScope::NamedValues,
        _ => return None,
    };
    if scope == TableSelectionScope::NamedValues
        && group.is_none()
        && ["all", "所有"].iter().any(|cue| has(&question.words, cue))
    {
        return None;
    }
    let mut covered = question.base_coverage();
    request.cover(question, scope, &mut covered);
    if multipart_count > 1
        && !multipart::cover_scope(&question.words, multipart_count, &mut covered)
    {
        return None;
    }
    if let Some((_, hits)) = &group {
        mark(&mut covered, hits);
    }
    if let Some(group) = &physical {
        mark(&mut covered, &group.hits);
    }
    if !grid.row_groups.is_empty() {
        let first = table.text.get(grid.row_groups[0].label.clone())?;
        let facet = tokens(first).into_iter().next()?;
        let plural = if facet == "batch" {
            "batches".to_owned()
        } else {
            format!("{facet}s")
        };
        for phrase in [format!("all {plural}"), format!("which {facet}")] {
            mark(&mut covered, &matches(&question.words, &tokens(&phrase)));
        }
    }
    cover_bound_labels(question, table, grid, &rows, &columns, &mut covered);
    if let Some([noun]) = grid.headers.first().map(Vec::as_slice) {
        let word = noun.to_ascii_lowercase();
        let word = word
            .split_once(" and ")
            .map_or(word.as_str(), |(entity, _)| entity);
        mark(&mut covered, &matches(&question.words, &tokens(word)));
        if word.bytes().all(|byte| byte.is_ascii_alphabetic()) && !word.ends_with('s') {
            mark(
                &mut covered,
                &matches(&question.words, &tokens(&format!("{word}s"))),
            );
        }
    }
    if scope == TableSelectionScope::WholeColumn {
        let row_labels: Vec<_> = grid
            .rows
            .iter()
            .filter_map(|row| {
                let range = row.first()?.as_ref()?;
                table.text.get(range.clone()).map(tokens)
            })
            .collect();
        let caption = caption_terms(caption);
        let subgroups = question.words.iter().zip(&covered).any(|(word, covered)| {
            if *covered {
                return false;
            }
            let matching_rows = row_labels
                .iter()
                .filter(|label| label.contains(word))
                .count();
            (0 < matching_rows && matching_rows < row_labels.len())
                || caption.windows(3).any(|phrase| {
                    (phrase[0] == *word || phrase[2] == *word)
                        && matches!(phrase[1].as_str(), "and" | "or" | "versus" | "vs")
                })
        });
        if subgroups {
            return None;
        }
    }
    let mut extended = question.matches_caption_scope(&covered, table, extension)?;
    let requires_complete_rows =
        physical.is_some() || group.is_some() || scope == TableSelectionScope::WholeColumn;
    let row_indexes: Vec<_> = if let Some((rows, _)) = group {
        rows
    } else if scope == TableSelectionScope::WholeColumn {
        (0..grid.rows.len()).collect()
    } else {
        rows.iter().map(|binding| binding.index).collect()
    };
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for row in row_indexes {
        for column in &columns {
            let (field, cell) = bound_cell(table, grid, row, column.index)?;
            let number = crate::answer::decimal::parse_for_ordering(table.text.get(cell.clone())?)?;
            if (request.percent && !number.is_percent() && !field.column.contains('%'))
                || !seen.insert((
                    tokens(&field.row),
                    tokens(&field.column),
                    field.row_group.clone(),
                ))
            {
                return None;
            }
            candidates.push((field, cell, number));
        }
    }
    let mut winner = 0;
    let mut winners = Vec::new();
    let [(first_field, _, _), _, ..] = candidates.as_slice() else {
        return None;
    };
    for (i, (field, _, value)) in candidates.iter().enumerate() {
        extended |= same_measure(first_field, field, table, extension)?;
        let order = value.compare(&candidates[winner].2)?;
        let wins = match request.operation {
            TableExtremumKind::Maximum => order == Ordering::Greater,
            TableExtremumKind::Minimum => order == Ordering::Less,
        };
        if wins {
            winner = i;
            winners.clear();
        }
        if wins || order == Ordering::Equal {
            winners.push(i);
        }
    }
    let selection = TableSelection {
        operation: request.operation,
        table: table.number,
        scope,
        compared: candidates.len(),
        winners: winners.len(),
        parts: Vec::new(),
    };
    let winners = winners
        .into_iter()
        .map(|i| {
            let (field, range, _) = &candidates[i];
            (field.clone(), range.clone())
        })
        .collect();
    Some(SelectionProof {
        selection,
        winners,
        caption_used: extended,
        requires_complete_rows,
    })
}

fn row_group_scope(
    question: &Question,
    table: &TableText,
    grid: &TableGrid,
) -> Option<(Vec<usize>, Vec<Range<usize>>)> {
    let [header] = grid.headers.first()?.as_slice() else {
        return None;
    };
    let header = tokens(header);
    let [_, conjunction, facet] = header.as_slice() else {
        return None;
    };
    if conjunction != "and"
        || !matches!(
            facet.as_str(),
            "condition" | "dataset" | "split" | "task" | "configuration"
        )
    {
        return None;
    }
    let mut groups = std::collections::BTreeMap::<Vec<String>, Vec<usize>>::new();
    for (index, row) in grid.rows.iter().enumerate() {
        let label = table.text.get(row.first()?.as_ref()?.clone())?;
        let (name, group) = label.strip_suffix(')')?.rsplit_once(" (")?;
        let label = tokens(group);
        if name.trim().is_empty() || label.is_empty() || group.contains(['(', ')']) {
            return None;
        }
        groups.entry(label).or_default().push(index);
    }
    let mut found = None;
    for (group, rows) in groups {
        let mut suffix = group.clone();
        suffix.push(facet.clone());
        let mut prefix = vec![facet.clone()];
        prefix.extend(group);
        let mut hits = matches(&question.words, &suffix);
        hits.extend(matches(&question.words, &prefix));
        if hits.is_empty() {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((rows, hits));
    }
    found
}

fn joined_options(words: &[String], options: &[Binding]) -> bool {
    options.iter().any(|left| {
        options
            .iter()
            .filter(|right| left.index != right.index)
            .any(|right| {
                left.hits.iter().any(|a| {
                    right.hits.iter().any(|b| {
                        a.end + 1 == b.start
                            && matches!(words[a.end].as_str(), "and" | "or" | "和" | "与")
                    })
                })
            })
    })
}
