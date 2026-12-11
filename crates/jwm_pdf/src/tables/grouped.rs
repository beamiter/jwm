//! Numbered row groups sharing one set of numeric columns.

use super::*;

const MAX_GROUPS: usize = 32;
const MAX_ROW_GAP: f64 = 20.0;

#[derive(Clone, Copy)]
struct Divider<'a> {
    name: &'a str,
    number: u32,
    center: f64,
}

fn divider<'a>(page: &'a PageText, row: &Row<'_>) -> Option<Divider<'a>> {
    let [name, number] = row.words.as_slice() else {
        return None;
    };
    let name = page.text.get(name.range.clone())?;
    if !["batch", "fold", "group", "round", "trial"]
        .iter()
        .any(|label| name.eq_ignore_ascii_case(label))
    {
        return None;
    }
    let number = page.text.get(number.range.clone())?.parse().ok()?;
    Some(Divider {
        name,
        number,
        center: midpoint(row.bounds.x_min, row.bounds.x_max),
    })
}

pub(super) struct Legacy<'a> {
    pub(super) text: &'a str,
    pub(super) first_divider: &'a TextWord,
    pub(super) header_rows: usize,
}

pub(super) fn recover(
    page: &PageText,
    number: u32,
    caption_text: &str,
    lane: &Range<f64>,
    scope: &Range<f64>,
    caption: PdfRect,
    legacy: Option<Legacy<'_>>,
) -> Option<TableText> {
    let all = rows(page, lane, scope, caption);
    let (header, first, prefix) = if let Some(legacy) = legacy {
        let first = all
            .iter()
            .position(|row| row.words[0].range == legacy.first_divider.range)?;
        (
            first.checked_sub(legacy.header_rows)?,
            first,
            Some(legacy.text),
        )
    } else {
        // The first two visible rows after the caption must be the actual
        // header and a numbered divider on this same page and column.
        let header = all
            .iter()
            .position(|row| row.bounds.y_min > caption.y_max)?;
        let first = header + 1;
        let header_row = &all[header];
        let mark_row = all.get(first)?;
        if header_row.bounds.y_min - caption.y_max > 48.0
            || mark_row.bounds.y_min - header_row.bounds.y_max > MAX_ROW_GAP
            || !header_row.numbers.is_empty()
            || cells(header_row, 0).len() < 3
        {
            return None;
        }
        (header, first, None)
    };
    let header_rows = first - header;
    let first_mark = divider(page, &all[first])?;
    let (_, columns) = data_cells(page, all.get(first + 1)?)?;
    if columns.len() < 2
        || columns[0].bounds.x_min > first_mark.center
        || columns.last()?.bounds.x_max < first_mark.center
    {
        return None;
    }

    let mut groups = Vec::new();
    let mut data_count = 0;
    let mut next = first;
    let mut expected = first_mark.number;
    while let Some(mark) = all.get(next).and_then(|row| divider(page, row)) {
        if !mark.name.eq_ignore_ascii_case(first_mark.name)
            || (mark.center - first_mark.center).abs() > 12.0
        {
            break;
        }
        if mark.number != expected || groups.len() == MAX_GROUPS {
            return None;
        }
        let mark_row = next;
        next += 1;
        let first_data = data_count;
        while let Some(row) = all.get(next) {
            if row.bounds.y_min >= caption.y_min && all[first].bounds.y_min < caption.y_min
                || row.bounds.y_min - all[next - 1].bounds.y_max > MAX_ROW_GAP
            {
                break;
            }
            let Some((_, cells)) = data_cells(page, row) else {
                break;
            };
            if cells.len() != columns.len()
                || cells.iter().zip(&columns).any(|(current, original)| {
                    let center = |cell: &Cell| midpoint(cell.bounds.x_min, cell.bounds.x_max);
                    (current.bounds.x_max - original.bounds.x_max).abs() > COLUMN_ALIGNMENT
                        && (center(current) - center(original)).abs() > COLUMN_ALIGNMENT
                })
            {
                break;
            }
            if data_count == MAX_GRID_ROWS {
                return None;
            }
            data_count += 1;
            next += 1;
        }
        if first_data == data_count {
            return None;
        }
        groups.push((mark_row - header, first_data..data_count));
        if all
            .get(next)
            .is_none_or(|row| row.bounds.y_min - all[next - 1].bounds.y_max > MAX_ROW_GAP)
        {
            break;
        }
        expected = expected.checked_add(1)?;
    }
    if groups.len() < 2 {
        return None;
    }
    let last = first_mark.number.checked_add(groups.len() as u32 - 1)?;
    if !matches_declared_range(caption_text, first_mark.name, first_mark.number, last) {
        return None;
    }

    let selected = &all[header..next];
    let region = selected
        .iter()
        .fold(selected[0].bounds, |bounds, row| union(bounds, row.bounds));
    let (text, spans) = write_table(page, caption_text, selected, region);
    // The same ordinal and old byte slices must still resolve after expansion.
    if text.len() > MAX_TABLE_BYTES || prefix.is_some_and(|old| !text.starts_with(old)) {
        return None;
    }

    let dividers: Vec<_> = groups.iter().map(|(row, _)| *row).collect();
    let (grid_rows, grid_spans): (Vec<_>, Vec<_>) = selected
        .iter()
        .zip(&spans)
        .enumerate()
        .filter(|(at, _)| !dividers.contains(at))
        .map(|(_, (row, spans))| (row.clone(), spans.clone()))
        .unzip();
    let mut grid = grid(page, &grid_rows, header_rows, &text, &grid_spans, false)?;
    if !grid.numeric_headers_unambiguous {
        return None;
    }
    for (at, rows) in groups {
        let label = span(&cell(&selected[at], 0..2), &spans[at])?;
        grid.row_groups.push(crate::TableRowGroup { label, rows });
    }
    let (row_extent_complete, part_row_extent_complete) = row_extent_complete(
        page,
        selected,
        header_rows + 1,
        Some(&grid),
        lane,
        scope,
        caption,
        &dividers,
    );
    Some(TableText {
        number,
        text,
        bounds: union(caption, region),
        grid: Some(grid),
        row_extent_complete,
        part_row_extent_complete,
    })
}

pub(super) fn starts_after_divider(page: &PageText, row: &Row<'_>) -> bool {
    divider(page, row).is_some()
}

// A printed range is stronger evidence than the physical run alone. A
// missing final batch must not disappear when no further row is visible.
fn matches_declared_range(caption: &str, name: &str, first: u32, last: u32) -> bool {
    let words: Vec<_> = caption
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words
        .windows(5)
        .filter(|part| {
            part[0].eq_ignore_ascii_case(name)
                && part[3].eq_ignore_ascii_case(name)
                && ["through", "to"]
                    .iter()
                    .any(|join| part[2].eq_ignore_ascii_case(join))
        })
        .all(|part| part[1].parse::<u32>() == Ok(first) && part[4].parse::<u32>() == Ok(last))
}
