//! Compare verified table parts while keeping all quotations page-local.

use super::{
    AnswerError, Citation, Claim, EvidenceContext, Generation, PreparedSources, Question, Request,
    SelectionProof, TableGrid, TableText, VerifiedPassage, check_active, cite, has, heading_range,
    mark, matches, select, source_is_ambiguous, tokens,
};
use crate::{answer::TableSelectionPart, semantic_index::NamedPdfTable};
use std::collections::HashSet;

const WHOLE_TABLE: &[&str] = &[
    "complete table",
    "entire table",
    "whole table",
    "multipart table",
    "multi part table",
    "multipage table",
    "multi page table",
    "全表",
    "跨页表",
    "跨页表格",
];

pub(super) fn cover_scope(words: &[String], parts: usize, covered: &mut [bool]) -> bool {
    let phrases_for_two = [
        "both parts",
        "both pages",
        "two parts",
        "two pages",
        "两部分",
        "两页",
    ];
    if parts != 2 && phrases_for_two.iter().any(|phrase| has(words, phrase))
        || words.windows(2).any(|pair| {
            matches!(pair[1].as_str(), "parts" | "pages")
                && pair[0].parse::<usize>().is_ok_and(|count| count != parts)
        })
    {
        return false;
    }
    let mut general = vec![false; words.len()];
    for phrase in WHOLE_TABLE {
        mark(&mut general, &matches(words, &tokens(phrase)));
    }
    // A restriction to one physical part cannot attest the entire comparison.
    if words
        .iter()
        .zip(&general)
        .any(|(word, admitted)| !*admitted && matches!(word.as_str(), "part" | "page" | "第"))
    {
        return false;
    }
    for (covered, general) in covered.iter_mut().zip(general) {
        *covered |= general;
    }
    for phrase in ["all parts", "all pages", "所有部分"] {
        mark(covered, &matches(words, &tokens(phrase)));
    }
    if parts == 2 {
        for phrase in phrases_for_two {
            mark(covered, &matches(words, &tokens(phrase)));
        }
    }
    for unit in ["parts", "pages"] {
        mark(covered, &matches(words, &[parts.to_string(), unit.into()]));
        for separator in ["through", "to"] {
            mark(
                covered,
                &matches(
                    words,
                    &[unit.into(), "1".into(), separator.into(), parts.to_string()],
                ),
            );
        }
    }
    true
}

pub(super) fn answer(
    sources: &PreparedSources,
    context: &EvidenceContext<'_>,
    question: &Question,
    request: &Request,
    number: u32,
) -> Result<Generation<Vec<Claim>>, AnswerError> {
    let mut checked = HashSet::new();
    for location in sources.passages.iter().map(VerifiedPassage::location) {
        check_active(context.cancel)?;
        if location.part().page().is_none()
            || !request.matches_source(question, location.relative_path())
            || !checked.insert((
                location.root_path(),
                location.relative_path(),
                location.version_key(),
            ))
        {
            continue;
        }
        let Some(multipart) = context.index.read_multipart_table(
            context.store,
            context.space,
            location,
            number,
            context.cancel,
        )?
        else {
            continue;
        };
        let Some((view, starts)) = comparison_view(&multipart.parts) else {
            continue;
        };
        let extension = multipart.parts[0]
            .table
            .caption
            .as_ref()
            .map(|(_, text)| text.as_str());
        let Some(proof) = select(question, request, &view, extension, multipart.parts.len()) else {
            continue;
        };
        if source_is_ambiguous(sources, context, question, request, location, number)? {
            return Ok(Generation::InsufficientEvidence);
        }
        let claims = materialize(proof, multipart.parts, multipart.declarations, &starts)?;
        check_active(context.cancel)?;
        return Ok(Generation::Ready(claims));
    }
    Ok(Generation::InsufficientEvidence)
}

fn comparison_view(parts: &[NamedPdfTable]) -> Option<(TableText, Vec<usize>)> {
    let first = &parts.first()?.table.view;
    let mut grid = TableGrid {
        headers: first.grid.as_ref()?.headers.clone(),
        rows: Vec::new(),
        row_groups: Vec::new(),
        numeric_headers_unambiguous: true,
    };
    let mut text = String::new();
    let mut starts = Vec::with_capacity(parts.len());
    for part in parts {
        let view = &part.table.view;
        let part_grid = view.grid.as_ref()?;
        if view.number != first.number
            || !part_grid.numeric_headers_unambiguous
            || !part_grid.row_groups.is_empty()
            || part_grid.headers != grid.headers
        {
            return None;
        }
        let start = text.len();
        starts.push(start);
        text.push_str(&view.text);
        text.push('\n');
        grid.rows.extend(part_grid.rows.iter().map(|row| {
            row.iter()
                .map(|cell| {
                    cell.as_ref()
                        .map(|range| start + range.start..start + range.end)
                })
                .collect()
        }));
    }
    // This text is only a comparison view. Original parts retain their own
    // page-local byte offsets for citation, readback and preview.
    Some((
        TableText {
            number: first.number,
            text,
            bounds: first.bounds,
            grid: Some(grid),
            row_extent_complete: true,
            part_row_extent_complete: true,
        },
        starts,
    ))
}

fn materialize(
    mut proof: SelectionProof,
    parts: Vec<NamedPdfTable>,
    declarations: Vec<(crate::semantic_index::EvidenceLocator, String)>,
    starts: &[usize],
) -> Result<Vec<Claim>, AnswerError> {
    let mut witnesses = Vec::new();
    if proof.caption_used {
        let (location, text) = parts[0]
            .table
            .caption
            .clone()
            .ok_or(AnswerError::InvalidAnswer)?;
        witnesses.push(quote_declaration(location, text)?);
    }
    for (location, text) in declarations {
        witnesses.push(quote_declaration(location, text)?);
    }
    let mut locations = Vec::new();
    let mut headings = Vec::new();
    for part in parts {
        let range = part.location.part().byte_range();
        let header = heading_range(&part.table.view, &range)?;
        let page = part
            .location
            .part()
            .page()
            .ok_or(AnswerError::InvalidAnswer)?;
        let rows = part
            .table
            .view
            .grid
            .as_ref()
            .ok_or(AnswerError::InvalidAnswer)?
            .rows
            .len();
        proof
            .selection
            .parts
            .push(TableSelectionPart { page, rows });
        let passage = VerifiedPassage {
            location: part.location,
            text: part.table.view.text,
        };
        headings.push(cite(&passage, &range, header)?);
        locations.push((passage, range));
    }
    proof
        .winners
        .into_iter()
        .enumerate()
        .map(|(index, (field, range))| {
            let part = starts
                .partition_point(|&start| start <= range.start)
                .checked_sub(1)
                .ok_or(AnswerError::InvalidAnswer)?;
            let start = starts[part];
            let (passage, source_range) = &locations[part];
            let primary = cite(
                passage,
                source_range,
                range.start - start..range.end - start,
            )?;
            let mut citations = vec![primary, headings[part].clone()];
            if index == 0 {
                citations.extend(
                    headings
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != part)
                        .map(|(_, heading)| heading.clone()),
                );
                citations.extend(witnesses.iter().cloned());
            }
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
        .collect()
}

fn quote_declaration(
    location: crate::semantic_index::EvidenceLocator,
    text: String,
) -> Result<Citation, AnswerError> {
    let witness = VerifiedPassage { location, text };
    witness.cite_range(0..witness.text().len())
}
