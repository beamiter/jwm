//! Recover rows of captioned numeric tables from visible word positions.

use crate::{PageText, PdfRect, TableGrid, TableText, TextWord};
use std::{collections::HashSet, ops::Range};

mod grouped;

const MAX_TABLES: usize = 16;
const MAX_CAPTIONS: usize = 64;
const MAX_TABLE_BYTES: usize = 24 * 1024;
const CAPTION_DISTANCE: f64 = 52.0;
const TABLE_NEIGHBORHOOD: f64 = 320.0;
const ROW_ALIGNMENT: f64 = 2.5;
const COLUMN_ALIGNMENT: f64 = 3.0;
const CELL_GAP: f64 = 4.0;
const GRID_GAP: f64 = 8.0;
const MAX_GRID_COLUMNS: usize = 32;
const MAX_GRID_ROWS: usize = 128;

#[derive(Clone)]
struct Row<'a> {
    words: Vec<&'a TextWord>,
    bounds: PdfRect,
    numbers: Vec<f64>,
}

pub(crate) fn extract(page: &PageText) -> Vec<TableText> {
    let mut captions = Vec::new();
    let mut lines = Vec::new();
    let mut offset = 0;
    let mut next_word = 0;
    let center = page.width_points / 2.0;
    let mut left_edges = Vec::new();
    let mut right_edges = Vec::new();
    for line in page.text.split_inclusive('\n') {
        let end = offset + line.len();
        let start = next_word;
        while next_word < page.words.len() && page.words[next_word].range.start < end {
            next_word += 1;
        }
        if let Some(bounds) = page.words.get(start..next_word).and_then(rect) {
            lines.push((line.trim(), bounds));
            if captions.len() < MAX_CAPTIONS
                && let Some(number) = caption_number(line.trim())
            {
                captions.push((line.trim(), number, bounds));
            } else if bounds.x_max - bounds.x_min >= page.width_points * 0.20 {
                let line_center = midpoint(bounds.x_min, bounds.x_max);
                if line_center < center - page.width_points * 0.10
                    && bounds.x_max <= center + page.width_points * 0.05
                {
                    left_edges.push(bounds.x_max);
                } else if line_center > center + page.width_points * 0.10
                    && bounds.x_min >= center - page.width_points * 0.05
                {
                    right_edges.push(bounds.x_min);
                }
            }
        }
        offset = end;
    }
    let gutter = if left_edges.len() >= 4 && right_edges.len() >= 4 {
        left_edges.sort_by(f64::total_cmp);
        right_edges.sort_by(f64::total_cmp);
        let (left, right) = (
            left_edges[left_edges.len() / 2],
            right_edges[right_edges.len() / 2],
        );
        (left < right).then(|| midpoint(left, right))
    } else {
        None
    };
    let mut result: Vec<TableText> = Vec::new();
    let mut grouped_views = Vec::new();
    // Keep the existing recognition pass and its ordinals byte-for-byte.
    // Only append previously missed tables with a witnessed wrapped caption.
    for wrapped in [false, true] {
        for (caption, number, bounds) in captions.iter().copied() {
            if result.len() == MAX_TABLES {
                break;
            }
            let bounds = if wrapped {
                let extended = continuation_bounds(&lines, bounds);
                if extended.y_max == bounds.y_max {
                    continue;
                }
                extended
            } else {
                bounds
            };
            let lane = if let Some(gutter) = gutter {
                if bounds.x_max <= gutter {
                    0.0..gutter
                } else if bounds.x_min >= gutter {
                    gutter..page.width_points
                } else {
                    0.0..page.width_points
                }
            } else {
                0.0..page.width_points
            };
            // A second caption in the same column limits which rows this caption
            // can claim, even when two tables are placed close together.
            let mut band = bounds.y_min - TABLE_NEIGHBORHOOD..bounds.y_max + TABLE_NEIGHBORHOOD;
            let mut scope = 0.0..page.height_points;
            for (_, _, other) in &captions {
                if !lane.contains(&midpoint(other.x_min, other.x_max)) {
                    continue;
                }
                if other.y_max < bounds.y_min {
                    band.start = band.start.max(other.y_max);
                    scope.start = scope.start.max(other.y_max);
                } else if other.y_min > bounds.y_max {
                    band.end = band.end.min(other.y_min);
                    scope.end = scope.end.min(other.y_min);
                }
            }
            // An explicitly numbered part can extend beyond the ordinary
            // local caption neighborhood. Its visible row run is still
            // bounded by physical page/lane and neighboring table captions.
            if declared_part(caption) {
                band = scope.clone();
            }
            let rows = rows(page, &lane, &band, bounds);
            let Some(body) = nearest_body(&rows, bounds)
                .or_else(|| nearest_single_body(page, &rows, bounds, declared_part(caption)))
            else {
                if rows
                    .iter()
                    .any(|row| grouped::starts_after_divider(page, row))
                    && let Some(view) = grouped::recover(
                        page,
                        number,
                        caption,
                        &lane,
                        &scope,
                        continuation_bounds(&lines, bounds),
                        None,
                    )
                {
                    grouped_views.push((None, view));
                }
                continue;
            };
            let data = rows[body.clone()]
                .iter()
                .fold(rows[body.start].bounds, |data, row| union(data, row.bounds));
            let mut head = body.start;
            // Include aligned header bands in the exact visual order, including
            // grouped headings that sit above the individual column labels.
            for _ in 0..3 {
                let Some(previous) = head.checked_sub(1) else {
                    break;
                };
                let candidate = &rows[previous];
                let next = &rows[head];
                if (candidate.bounds.y_max <= bounds.y_min && next.bounds.y_min >= bounds.y_max)
                    || next.bounds.y_min - candidate.bounds.y_max > 16.0
                    || candidate.words.len() > 24
                    || candidate.bounds.x_min < data.x_min - 10.0
                    || candidate.bounds.x_max > data.x_max + 22.0
                    || (!has_gap(&candidate.words) && candidate.words.len() > 8)
                    || !candidate.numbers.is_empty()
                {
                    break;
                }
                head = previous;
            }
            let region = rows[head..body.end]
                .iter()
                .fold(rows[head].bounds, |region, row| union(region, row.bounds));
            if result.iter().any(|table| overlaps(table.bounds, region)) {
                continue;
            }
            let selected = &rows[head..body.end];
            let (text, spans) = write_table(page, caption, selected, region);
            if text.len() <= MAX_TABLE_BYTES {
                let mut grid = grid(
                    page,
                    selected,
                    body.start - head,
                    &text,
                    &spans,
                    declared_part(caption),
                );
                if wrapped && let Some(grid) = &mut grid {
                    // Do not expose a leaf such as "sem" as an independent
                    // metric when the same leaf elsewhere needs a group.
                    // Legacy grids retain their canonical interpretation.
                    if grid.headers.iter().skip(1).any(|path| {
                        path.len() == 1
                            && grid
                                .headers
                                .iter()
                                .skip(1)
                                .any(|other| other.len() > 1 && other.last() == path.last())
                    }) {
                        grid.numeric_headers_unambiguous = false;
                    }
                }
                let caption_bounds = continuation_bounds(&lines, bounds);
                let (row_extent_complete, part_row_extent_complete) = row_extent_complete(
                    page,
                    selected,
                    body.start - head,
                    grid.as_ref(),
                    &lane,
                    &scope,
                    caption_bounds,
                    &[],
                );
                let table = TableText {
                    number,
                    text,
                    bounds: union(bounds, region),
                    grid,
                    row_extent_complete,
                    part_row_extent_complete,
                };
                if let Some(divider) = body.start.checked_sub(1)
                    && divider > head
                    && grouped::starts_after_divider(page, &rows[divider])
                    && let Some(expanded) = grouped::recover(
                        page,
                        number,
                        caption,
                        &lane,
                        &scope,
                        caption_bounds,
                        Some(grouped::Legacy {
                            text: &table.text,
                            first_divider: rows[divider].words[0],
                            header_rows: divider - head,
                        }),
                    )
                {
                    grouped_views.push((Some(result.len()), expanded));
                }
                result.push(table);
            }
        }
    }
    // Detect all legacy tables first. An expanded rectangle cannot hide
    // another table or renumber the old ordinals used by saved citations.
    for (replace, view) in grouped_views {
        if result
            .iter()
            .enumerate()
            .any(|(index, other)| Some(index) != replace && overlaps(other.bounds, view.bounds))
        {
            continue;
        }
        if let Some(index) = replace {
            result[index] = view;
        } else if result.len() < MAX_TABLES {
            result.push(view);
        }
    }
    result
}

fn row_extent_complete(
    page: &PageText,
    selected: &[Row<'_>],
    body: usize,
    grid: Option<&TableGrid>,
    lane: &Range<f64>,
    scope: &Range<f64>,
    caption: PdfRect,
    dividers: &[usize],
) -> (bool, bool) {
    let Some(grid) = grid else {
        return (false, false);
    };
    let data: Vec<_> = selected
        .iter()
        .enumerate()
        .skip(body)
        .filter(|(index, _)| !dividers.contains(index))
        .map(|(_, row)| row)
        .collect();
    if data.is_empty()
        || grid.rows.len() != data.len()
        || data
            .last()
            .is_none_or(|row| row.bounds.y_max >= page.height_points - 1.0)
        || grid.rows.iter().any(|row| row.iter().any(Option::is_none))
    {
        return (false, false);
    }
    let mut standalone = data.last().unwrap().bounds.y_max < page.height_points - 72.0;
    let mut lefts = Vec::new();
    let mut rights = Vec::new();
    let mut first_value = f64::INFINITY;
    for row in data {
        let Some((label, values)) = data_cells(page, row) else {
            return (false, false);
        };
        lefts.push(label.bounds.x_min);
        first_value = first_value.min(values[0].bounds.x_min);
        rights.extend(values.iter().map(|value| value.bounds.x_max));
    }
    let consumed: HashSet<_> = selected
        .iter()
        .flat_map(|row| &row.words)
        .map(|word| (word.range.start, word.range.end))
        .collect();
    for word in &page.words {
        if !lane.contains(&midpoint(word.bounds.x_min, word.bounds.x_max))
            || !scope.contains(&midpoint(word.bounds.y_min, word.bounds.y_max))
        {
            continue;
        }
        let text = page.text.get(word.range.clone()).unwrap_or_default();
        let token = text
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        if matches!(token.as_str(), "continued" | "continuation" | "cont")
            || token.contains("续表")
            || token.contains("下页")
        {
            standalone = false;
        }
    }
    let all_rows = rows(page, lane, scope, caption);
    let mut extent = scope.clone();
    // A separately captioned figure is a physical scope boundary, not an
    // omitted table row. Its axis labels can share the table's x coordinates.
    for row in &all_rows {
        let labels: Vec<_> = row
            .words
            .iter()
            .take(2)
            .map(|word| page.text.get(word.range.clone()).unwrap_or_default())
            .collect();
        if labels.len() == 2
            && matches!(labels[0], "Figure" | "Fig.")
            && row.words.len() >= 3
            && row.numbers.is_empty()
            && labels[1].ends_with([':', '.'])
            && labels[1]
                .trim_end_matches([':', '.'])
                .parse::<u32>()
                .is_ok()
        {
            if row.bounds.y_max < selected[0].bounds.y_min {
                extent.start = extent.start.max(row.bounds.y_max);
            } else if row.bounds.y_min > selected.last().unwrap().bounds.y_max {
                extent.end = extent.end.min(row.bounds.y_min);
            }
        }
    }
    // Scan beyond the extractor's 320pt neighborhood and 20pt row-run gap.
    // A skipped high/low row, N/A row, orphan value or separate aligned run
    // must not disappear from a whole-table extremum's candidate universe.
    for row in &all_rows {
        if !extent.contains(&midpoint(row.bounds.y_min, row.bounds.y_max)) {
            continue;
        }
        let omitted: Vec<_> = row
            .words
            .iter()
            .filter(|word| !consumed.contains(&(word.range.start, word.range.end)))
            .collect();
        if omitted.is_empty() {
            continue;
        }
        let label_aligned = lefts
            .iter()
            .any(|left| (row.bounds.x_min - left).abs() <= 10.0);
        let alphabetic = omitted.iter().any(|word| {
            page.text
                .get(word.range.clone())
                .is_some_and(|text| text.chars().any(char::is_alphabetic))
        });
        let isolated_value = row.words.iter().enumerate().any(|(index, word)| {
            !consumed.contains(&(word.range.start, word.range.end))
                && rights
                    .iter()
                    .any(|right| (word.bounds.x_max - right).abs() <= COLUMN_ALIGNMENT)
                && (index == 0 || word.bounds.x_min - row.words[index - 1].bounds.x_max >= GRID_GAP)
        });
        let separated_lane = alphabetic
            && label_aligned
            && row.words.windows(2).any(|pair| {
                pair[0].bounds.x_max < first_value - GRID_GAP
                    && pair[1].bounds.x_min >= first_value - 10.0
                    && pair[1].bounds.x_min - pair[0].bounds.x_max >= GRID_GAP
            });
        // A short left-aligned line may be a missing row with an empty value.
        // Ignore it only with an adjacent, same-margin dense prose witness.
        let sparse_label = alphabetic && label_aligned && row.bounds.x_max < first_value - GRID_GAP;
        let in_prose = all_rows.iter().any(|other| {
            let gap =
                (row.bounds.y_min - other.bounds.y_max).max(other.bounds.y_min - row.bounds.y_max);
            (0.0..=5.0).contains(&gap)
                && (row.bounds.x_min - other.bounds.x_min).abs() <= COLUMN_ALIGNMENT
                && other.bounds.x_max > first_value + 20.0
                && other
                    .words
                    .iter()
                    .filter(|word| {
                        page.text
                            .get(word.range.clone())
                            .is_some_and(|text| text.chars().any(char::is_alphabetic))
                    })
                    .count()
                    >= 5
                && other
                    .words
                    .windows(2)
                    .all(|pair| pair[1].bounds.x_min - pair[0].bounds.x_max < GRID_GAP)
        });
        if isolated_value || separated_lane || (sparse_label && !in_prose) {
            return (false, false);
        }
    }
    // A first part need not contain the word "continued". Its sequence
    // declaration still prevents treating it as a complete standalone table.
    let caption_text = page
        .words
        .iter()
        .filter(|word| {
            (caption.y_min..=caption.y_max)
                .contains(&midpoint(word.bounds.y_min, word.bounds.y_max))
                && lane.contains(&midpoint(word.bounds.x_min, word.bounds.x_max))
        })
        .filter_map(|word| page.text.get(word.range.clone()))
        .collect::<Vec<_>>()
        .join(" ");
    (standalone && !declared_part(&caption_text), true)
}

fn declared_part(text: &str) -> bool {
    const PUNCTUATION: [char; 10] = ['(', ')', '[', ']', '（', '）', '.', ',', ';', ':'];
    let words: Vec<_> = text.split_whitespace().collect();
    words.windows(4).any(|part| {
        if !part[0].trim_matches(PUNCTUATION).eq_ignore_ascii_case("part")
            || !part[2].trim_matches(PUNCTUATION).eq_ignore_ascii_case("of")
        {
            return false;
        }
        let number = |word: &str| word.trim_matches(PUNCTUATION).parse::<u32>();
        matches!((number(part[1]), number(part[3])), (Ok(n), Ok(total)) if total > 1 && total <= 128 && n > 0 && n <= total)
    })
}

fn continuation_bounds(lines: &[(&str, PdfRect)], caption: PdfRect) -> PdfRect {
    let mut bounds = caption;
    // A continuation is a sibling line at the caption's own left edge,
    // inside its width, with ordinary inter-line spacing. A new caption,
    // indented table header, blank band or detached prose ends the block.
    for _ in 0..7 {
        let next = lines
            .iter()
            .filter(|(_, line)| {
                line.y_min >= bounds.y_max
                    && (line.x_min - caption.x_min).abs() <= COLUMN_ALIGNMENT
                    && line.x_max <= caption.x_max + COLUMN_ALIGNMENT
            })
            .min_by(|(_, a), (_, b)| a.y_min.total_cmp(&b.y_min));
        let Some((text, next)) = next else { break };
        let gap = next.y_min - bounds.y_max;
        let words: Vec<_> = text.split_whitespace().collect();
        let numbers = words.iter().filter(|word| numeric(word)).count();
        if gap > 4.0
            || caption_number(text).is_some()
            || (numbers >= 2 && numbers * 2 >= words.len())
        {
            break;
        }
        bounds = union(bounds, *next);
    }
    bounds
}

pub(crate) fn caption_number(line: &str) -> Option<u32> {
    let rest = line
        .strip_prefix("Table ")
        .or_else(|| line.strip_prefix("TABLE "))
        .or_else(|| line.strip_prefix('表'))?
        .trim_start();
    let (number, title) = rest.split_once(['.', ':', '：', '、'])?;
    if !title.trim().is_empty() && number.len() <= 5 {
        number.trim().parse().ok()
    } else {
        None
    }
}

fn rows<'a>(
    page: &'a PageText,
    lane: &Range<f64>,
    band: &Range<f64>,
    caption: PdfRect,
) -> Vec<Row<'a>> {
    let middle = |word: &TextWord| midpoint(word.bounds.y_min, word.bounds.y_max);
    let mut words: Vec<_> = page
        .words
        .iter()
        .filter(|word| {
            lane.contains(&midpoint(word.bounds.x_min, word.bounds.x_max))
                && band.contains(&middle(word))
                && !(caption.y_min..=caption.y_max).contains(&middle(word))
        })
        .collect();
    words.sort_by(|a, b| middle(a).total_cmp(&middle(b)));
    let mut rows = Vec::<Row>::new();
    for band in words.chunk_by(|a, b| (middle(a) - middle(b)).abs() <= ROW_ALIGNMENT) {
        let mut words = band.to_vec();
        words.sort_by(|a, b| a.bounds.x_min.total_cmp(&b.bounds.x_min));
        let bounds = words
            .iter()
            .fold(words[0].bounds, |region, word| union(region, word.bounds));
        let numbers = if has_gap(&words) {
            words
                .iter()
                .filter(|word| numeric(page.text.get(word.range.clone()).unwrap_or("")))
                .map(|word| word.bounds.x_max)
                .collect()
        } else {
            Vec::new()
        };
        rows.push(Row {
            words,
            bounds,
            numbers,
        });
    }
    rows
}

fn nearest_body(rows: &[Row<'_>], caption: PdfRect) -> Option<Range<usize>> {
    let mut nearest = None::<(f64, Range<usize>)>;
    let mut start = 0;
    while start < rows.len() {
        let mut end = start + 1;
        while end < rows.len() {
            let previous = &rows[end - 1];
            let next = &rows[end];
            if next.bounds.y_min - previous.bounds.y_max > 20.0
                || (previous.bounds.y_max <= caption.y_min && next.bounds.y_min >= caption.y_max)
                || !aligned(previous, next)
            {
                break;
            }
            end += 1;
        }
        if end - start >= 2 {
            let gap = if rows[start].bounds.y_min > caption.y_max {
                rows[start].bounds.y_min - caption.y_max
            } else {
                caption.y_min - rows[end - 1].bounds.y_max
            }
            .max(0.0);
            if gap <= CAPTION_DISTANCE && nearest.as_ref().is_none_or(|(best, _)| gap < *best) {
                nearest = Some((gap, start..end));
            }
        }
        start = end;
    }
    nearest.map(|(_, range)| range)
}

// A single numeric column has weaker evidence than the ordinary route: require
// three aligned numeric rows and a separate, physically aligned header pair.
// An explicitly sequenced physical part can be shorter with stricter header
// alignment; document-level part/count verification remains the caller's job.
fn nearest_single_body(
    page: &PageText,
    rows: &[Row<'_>],
    caption: PdfRect,
    explicit_part: bool,
) -> Option<Range<usize>> {
    let mut best = None::<(f64, Range<usize>)>;
    for start in 1..rows.len() {
        let Some((label, values)) = data_cells(page, &rows[start]) else {
            continue;
        };
        if values.len() != 1 {
            continue;
        }
        // A missing-value row may precede the first number, but cannot establish
        // the numeric lane. Find a bounded actual numeric reference instead.
        let Some(anchor) = rows[start..].iter().take(MAX_GRID_ROWS).find_map(|row| {
            let (_, values) = data_cells(page, row)?;
            (row.numbers.len() == 1 && values.len() == 1).then(|| values[0].bounds)
        }) else {
            continue;
        };
        let header = &rows[start - 1];
        let heads = cells(header, 0);
        if heads.len() != 2
            || !header.numbers.is_empty()
            || rows[start].bounds.y_min - header.bounds.y_max > 16.0
            || header.bounds.y_max > rows[start].bounds.y_min
            || heads[0].bounds.x_max >= anchor.x_min
            || (!header_contains_anchor(heads[1].bounds, anchor.x_max)
                && (midpoint(heads[1].bounds.x_min, heads[1].bounds.x_max)
                    - midpoint(anchor.x_min, anchor.x_max))
                .abs()
                    > 20.0)
            || (heads[0].bounds.x_min - label.bounds.x_min).abs() > 20.0
        {
            continue;
        }
        let mut end = start;
        let mut numeric_rows = 0;
        while end < rows.len() && end - start < MAX_GRID_ROWS {
            let row = &rows[end];
            let Some((_, next)) = data_cells(page, row) else {
                break;
            };
            let missing = next.len() == 1
                && next[0].words.len() == 1
                && page
                    .text
                    .get(row.words[next[0].words.start].range.clone())
                    .is_some_and(|text| {
                        matches!(text, "N/A" | "n/a" | "NA" | "-" | "−" | "–" | "—")
                    });
            if next.len() != 1
                || (row.numbers.len() != 1 && !missing)
                || (next[0].bounds.x_max - anchor.x_max).abs() > COLUMN_ALIGNMENT
                || (end > start && row.bounds.y_min - rows[end - 1].bounds.y_max > 20.0)
                || (rows[start].bounds.y_min < caption.y_min && row.bounds.y_min > caption.y_max)
            {
                break;
            }
            numeric_rows += usize::from(row.numbers.len() == 1);
            end += 1;
        }
        if numeric_rows < 3 && (!explicit_part || numeric_rows == 0) {
            continue;
        }
        if numeric_rows < 3
            && ((heads[0].bounds.x_min - label.bounds.x_min).abs() > COLUMN_ALIGNMENT
                || (!header_contains_anchor(heads[1].bounds, anchor.x_max)
                    && !header_contains_anchor(
                        heads[1].bounds,
                        midpoint(anchor.x_min, anchor.x_max),
                    )))
        {
            continue;
        }
        let gap = if rows[start].bounds.y_min > caption.y_max {
            rows[start].bounds.y_min - caption.y_max
        } else {
            caption.y_min - rows[end - 1].bounds.y_max
        }
        .max(0.0);
        if gap <= CAPTION_DISTANCE && best.as_ref().is_none_or(|(prior, _)| gap < *prior) {
            best = Some((gap, start..end));
        }
    }
    best.map(|(_, range)| range)
}

fn header_contains_anchor(header: PdfRect, anchor: f64) -> bool {
    (header.x_min - COLUMN_ALIGNMENT..=header.x_max + COLUMN_ALIGNMENT).contains(&anchor)
}

fn aligned(a: &Row<'_>, b: &Row<'_>) -> bool {
    if a.numbers.len() < 2 || b.numbers.len() < 2 {
        return false;
    }
    a.numbers
        .iter()
        .filter(|left| {
            b.numbers
                .iter()
                .any(|right| (*left - right).abs() <= COLUMN_ALIGNMENT)
        })
        .take(2)
        .count()
        == 2
}

fn has_gap(words: &[&TextWord]) -> bool {
    words
        .windows(2)
        .any(|pair| pair[1].bounds.x_min - pair[0].bounds.x_max >= CELL_GAP)
}

fn numeric(text: &str) -> bool {
    text.bytes().any(|c| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || ".,−+-%".contains(c))
}

fn write_table(
    page: &PageText,
    caption: &str,
    rows: &[Row<'_>],
    region: PdfRect,
) -> (String, Vec<Vec<Option<Range<usize>>>>) {
    let glyph = rows
        .iter()
        .flat_map(|row| row.words.iter())
        .find_map(|word| {
            let text = page.text.get(word.range.clone())?;
            numeric(text)
                .then(|| (word.bounds.x_max - word.bounds.x_min) / text.chars().count() as f64)
        })
        .unwrap_or(4.0)
        .clamp(2.5, 8.0);
    let mut text = caption.to_owned();
    let mut spans = Vec::with_capacity(rows.len());
    for row in rows {
        text.push('\n');
        let mut column = 0;
        let mut previous: Option<&TextWord> = None;
        let mut row_spans = Vec::with_capacity(row.words.len());
        for word in &row.words {
            let Some(raw) = page.text.get(word.range.clone()) else {
                row_spans.push(None);
                continue;
            };
            let position = ((word.bounds.x_min - region.x_min) / glyph).round() as usize;
            let spaces = match previous {
                None => position.min(128),
                Some(previous) if word.bounds.x_min - previous.bounds.x_max >= CELL_GAP => {
                    position.saturating_sub(column).clamp(2, 40)
                }
                Some(previous) if joins_small_caps(page, previous, word, raw) => 0,
                Some(_) => 1,
            };
            text.extend(std::iter::repeat_n(' ', spaces));
            let start = text.len();
            text.push_str(raw);
            row_spans.push(Some(start..text.len()));
            column += spaces + raw.chars().count();
            previous = Some(word);
        }
        spans.push(row_spans);
    }
    (text, spans)
}

#[derive(Clone)]
struct Cell {
    words: Range<usize>,
    bounds: PdfRect,
}

fn cell(row: &Row<'_>, words: Range<usize>) -> Cell {
    Cell {
        bounds: row.words[words.clone()]
            .iter()
            .fold(row.words[words.start].bounds, |bounds, word| {
                union(bounds, word.bounds)
            }),
        words,
    }
}

fn cells(row: &Row<'_>, start: usize) -> Vec<Cell> {
    let mut cells = Vec::new();
    let mut first = start;
    for next in start + 1..row.words.len() {
        if row.words[next].bounds.x_min - row.words[next - 1].bounds.x_max >= GRID_GAP {
            cells.push(cell(row, first..next));
            first = next;
        }
    }
    cells.push(cell(row, first..row.words.len()));
    cells
}

fn cell_token(text: &str) -> bool {
    matches!(
        text,
        "-" | "−" | "–" | "—" | "N/A" | "n/a" | "NA" | "±" | "*" | "†" | "‡"
    ) || (text.chars().any(|ch| ch.is_numeric())
        && text
            .chars()
            .all(|ch| ch.is_numeric() || ".,−+-%±*†‡eEkKmMbBgG".contains(ch)))
}

fn data_cells(page: &PageText, row: &Row<'_>) -> Option<(Cell, Vec<Cell>)> {
    let boundary = (1..row.words.len()).find(|&next| {
        row.words[next].bounds.x_min - row.words[next - 1].bounds.x_max >= 2.5
            && row.words[next..]
                .iter()
                .all(|word| page.text.get(word.range.clone()).is_some_and(cell_token))
    })?;
    let label = cell(row, 0..boundary);
    let mut values = Vec::new();
    let mut first = boundary;
    for next in boundary + 1..row.words.len() {
        // Distinct printed numbers often have only ordinary word spacing;
        // superscripts/annotations remain attached to their preceding value.
        if row.words[next].bounds.x_min - row.words[next - 1].bounds.x_max >= 2.5
            && page
                .text
                .get(row.words[next].range.clone())
                .is_some_and(|s| {
                    s.chars().any(char::is_numeric)
                        || matches!(s, "N/A" | "n/a" | "NA" | "-" | "−" | "–" | "—")
                })
        {
            values.push(cell(row, first..next));
            first = next;
        }
    }
    values.push(cell(row, first..row.words.len()));
    let cells = values;
    let visible = page
        .text
        .get(row.words[0].range.start..row.words[boundary - 1].range.end)?;
    (visible.chars().any(char::is_alphabetic) && !cells.is_empty()).then_some((label, cells))
}

fn span(cell: &Cell, ranges: &[Option<Range<usize>>]) -> Option<Range<usize>> {
    if !ranges.get(cell.words.clone())?.iter().all(Option::is_some) {
        return None;
    }
    Some(ranges[cell.words.start].as_ref()?.start..ranges[cell.words.end - 1].as_ref()?.end)
}

fn grid(
    page: &PageText,
    rows: &[Row<'_>],
    body: usize,
    text: &str,
    spans: &[Vec<Option<Range<usize>>>],
    explicit_part: bool,
) -> Option<TableGrid> {
    let data = &rows[body..];
    if !(1..=MAX_GRID_ROWS).contains(&data.len()) || (data.len() == 1 && !explicit_part) {
        return None;
    }
    let mut parsed = data
        .iter()
        .map(|row| data_cells(page, row))
        .collect::<Option<Vec<_>>>()?;
    let header_cells = rows[..body]
        .iter()
        .map(|row| cells(row, 0))
        .collect::<Vec<_>>();
    // One-row recovery is permitted only for a declared physical part with
    // one numeric lane and its separate label/metric header. It does not
    // generalize the weaker one-row multi-column geometry case.
    if data.len() == 1
        && (parsed[0].1.len() != 1 || header_cells.len() != 1 || header_cells[0].len() != 2)
    {
        return None;
    }
    if header_cells.len() == 1 {
        let reference = parsed.iter().max_by_key(|(_, cells)| cells.len())?;
        let first_header = header_cells[0].first()?;
        let has_label = first_header.bounds.x_max < reference.1[0].bounds.x_min;
        let numeric_headers = header_cells[0].len() - usize::from(has_label);
        if numeric_headers >= 2 && reference.1.len() > numeric_headers {
            let numeric_start = usize::from(has_label);
            let leaves = &header_cells[0][numeric_start..];
            let spacing = leaves
                .windows(2)
                .map(|pair| {
                    midpoint(pair[1].bounds.x_min, pair[1].bounds.x_max)
                        - midpoint(pair[0].bounds.x_min, pair[0].bounds.x_max)
                })
                .fold(f64::INFINITY, f64::min);
            for ((label, values), row) in parsed.iter_mut().zip(data) {
                let extra = values.len().checked_sub(numeric_headers)?;
                if extra > 0 {
                    let gap = values[extra].bounds.x_min - values[extra - 1].bounds.x_max;
                    if gap <= spacing * 2.0 {
                        return None;
                    }
                    *label = cell(row, 0..values[extra].words.start);
                    values.drain(..extra);
                }
            }
        }
    }
    let reference = parsed.iter().max_by_key(|(_, cells)| cells.len())?;
    let columns = &reference.1;
    if columns.len() >= MAX_GRID_COLUMNS {
        return None;
    }
    let anchors = columns
        .iter()
        .map(|cell| cell.bounds.x_max)
        .collect::<Vec<_>>();
    if anchors
        .windows(2)
        .any(|pair| !pair[0].is_finite() || pair[1] - pair[0] < GRID_GAP)
    {
        return None;
    }
    let tolerance = anchors
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let left = index
                .checked_sub(1)
                .map(|prior| anchors[index] - anchors[prior])
                .unwrap_or(f64::INFINITY);
            let right = anchors
                .get(index + 1)
                .map(|next| next - anchors[index])
                .unwrap_or(f64::INFINITY);
            if left.min(right).is_finite() {
                COLUMN_ALIGNMENT.max(left.min(right) * 0.35)
            } else {
                COLUMN_ALIGNMENT
            }
        })
        .collect::<Vec<_>>();
    let mut recovered = Vec::with_capacity(data.len());
    for (offset, (label, values)) in parsed.iter().enumerate() {
        let ranges = &spans[body + offset];
        let mut recovered_row = vec![None; anchors.len() + 1];
        recovered_row[0] = Some(span(label, ranges)?);
        for value in values {
            let index = anchors
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (*a - value.bounds.x_max)
                        .abs()
                        .total_cmp(&(*b - value.bounds.x_max).abs())
                })?
                .0;
            if (anchors[index] - value.bounds.x_max).abs() > tolerance[index]
                || recovered_row[index + 1].is_some()
            {
                return None;
            }
            recovered_row[index + 1] = Some(span(value, ranges)?);
        }
        recovered.push(recovered_row);
    }
    let centers = columns
        .iter()
        .map(|cell| midpoint(cell.bounds.x_min, cell.bounds.x_max))
        .collect::<Vec<_>>();
    let mut headers = vec![Vec::new(); anchors.len() + 1];
    let label_edge = midpoint(reference.0.bounds.x_max, columns[0].bounds.x_min);
    let mut bands = Vec::new();
    for (row_index, original_cells) in header_cells.iter().enumerate() {
        // Recover the leading label independently: anchor-based leaf splitting
        // deliberately excludes this column, and grouped cell segmentation can
        // otherwise discard its visible heading.
        let leading = rows[row_index]
            .words
            .iter()
            .take_while(|word| word.bounds.x_max < label_edge)
            .count();
        if leading > 0 {
            let label = cell(&rows[row_index], 0..leading);
            headers[0].push(text.get(span(&label, &spans[row_index])?)?.to_owned());
        }
        let mut aligned = None;
        // A final leaf band can have ordinary word spacing between columns.
        // Split only when every numeric anchor receives a contiguous label.
        if row_index + 1 == header_cells.len() && header_cells.len() > 1 {
            let row = &rows[row_index];
            let mut groups: Vec<Vec<usize>> = vec![Vec::new(); centers.len()];
            for (word_index, word) in row.words.iter().enumerate() {
                let center = midpoint(word.bounds.x_min, word.bounds.x_max);
                if center < label_edge {
                    continue;
                }
                let index = centers
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| (*a - center).abs().total_cmp(&(*b - center).abs()))
                    .unwrap()
                    .0;
                groups[index].push(word_index);
            }
            if groups
                .iter()
                .all(|group| !group.is_empty() && group.windows(2).all(|p| p[1] == p[0] + 1))
            {
                aligned = Some(
                    groups
                        .iter()
                        .map(|g| cell(row, g[0]..g[g.len() - 1] + 1))
                        .collect::<Vec<_>>(),
                );
            }
        }
        let cells = aligned.as_ref().unwrap_or(original_cells);
        let mut band = vec![0usize; centers.len()];
        for header in cells {
            let visible = text.get(span(header, &spans[row_index])?)?.to_owned();
            if midpoint(header.bounds.x_min, header.bounds.x_max) < label_edge {
                continue;
            }
            let covered = centers
                .iter()
                .enumerate()
                .filter(|(_, center)| {
                    **center >= header.bounds.x_min - COLUMN_ALIGNMENT
                        && **center <= header.bounds.x_max + COLUMN_ALIGNMENT
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if covered.len() > 1 {
                for index in covered {
                    headers[index + 1].push(visible.clone());
                    band[index] += 1;
                }
                continue;
            }
            let center = midpoint(header.bounds.x_min, header.bounds.x_max);
            let index = centers
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| (*a - center).abs().total_cmp(&(*b - center).abs()))?
                .0;
            let separation = centers
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .map(|(_, other)| (centers[index] - other).abs())
                .fold(f64::INFINITY, f64::min);
            let separation = if separation.is_finite() {
                separation
            } else {
                40.0
            };
            if (center - centers[index]).abs() <= separation * 0.48
                || (anchors.len() == 1 && header_contains_anchor(header.bounds, anchors[index]))
            {
                headers[index + 1].push(visible);
                band[index] += 1;
            }
        }
        if band.iter().any(|n| *n > 0) {
            bands.push(band);
        }
    }
    let leaves_unique = bands
        .last()
        .is_some_and(|band| band.iter().all(|n| *n == 1))
        && headers.iter().skip(1).all(|column| column.last().is_some())
        && {
            let leaves = headers
                .iter()
                .skip(1)
                .map(|column| column.last().unwrap())
                .collect::<Vec<_>>();
            leaves
                .iter()
                .enumerate()
                .all(|(i, leaf)| !leaves[..i].contains(leaf))
        };
    // A single leaf band may sit under one shared metric label. Distinct
    // groups are checked separately below using complete unique label paths.
    let single = leaves_unique
        && (bands.len() == 1
            || (bands.len() == 2
                && bands[0].iter().all(|n| *n == 1)
                && headers
                    .iter()
                    .skip(1)
                    .all(|column| column.len() == 2 && column[0] == headers[1][0])));
    let grouped = bands.len() == 2
        && bands[1].iter().all(|n| *n == 1)
        && bands[0].iter().all(|n| *n <= 1)
        && headers
            .iter()
            .skip(1)
            .all(|column| (1..=2).contains(&column.len()))
        && headers
            .iter()
            .skip(1)
            .enumerate()
            .all(|(i, column)| !headers[1..i + 1].contains(column))
        && headers
            .iter()
            .skip(1)
            .filter(|column| column.len() == 2)
            .count()
            >= 4
        && headers
            .iter()
            .skip(1)
            .filter(|column| column.len() == 2)
            .all(|column| {
                let positions = headers
                    .iter()
                    .skip(1)
                    .enumerate()
                    .filter(|(_, other)| other.len() == 2 && other[0] == column[0])
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                positions.len() >= 2 && positions.windows(2).all(|pair| pair[1] == pair[0] + 1)
            });
    Some(TableGrid {
        headers,
        rows: recovered,
        row_groups: Vec::new(),
        numeric_headers_unambiguous: single || grouped,
    })
}

fn joins_small_caps(page: &PageText, left: &TextWord, right: &TextWord, right_text: &str) -> bool {
    let left_height = left.bounds.y_max - left.bounds.y_min;
    let right_height = right.bounds.y_max - right.bounds.y_min;
    let gap = right.bounds.x_min - left.bounds.x_max;
    // Poppler can split small caps from regular capitals even when the
    // visible lettering is contiguous. Keep ordinary word gaps and cells.
    (-0.5..=1.0).contains(&gap)
        && (left_height - right_height).abs() >= 0.8
        && right_text
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_uppercase)
        && page
            .text
            .get(left.range.clone())
            .and_then(|text| text.as_bytes().last())
            .is_some_and(u8::is_ascii_uppercase)
}

fn rect(words: &[TextWord]) -> Option<PdfRect> {
    words.first().map(|first| {
        words
            .iter()
            .fold(first.bounds, |area, word| union(area, word.bounds))
    })
}

fn union(a: PdfRect, b: PdfRect) -> PdfRect {
    PdfRect {
        x_min: a.x_min.min(b.x_min),
        y_min: a.y_min.min(b.y_min),
        x_max: a.x_max.max(b.x_max),
        y_max: a.y_max.max(b.y_max),
    }
}

fn overlaps(a: PdfRect, b: PdfRect) -> bool {
    a.x_min < b.x_max && b.x_min < a.x_max && a.y_min < b.y_max && b.y_min < a.y_max
}

fn midpoint(a: f64, b: f64) -> f64 {
    (a + b) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_caption_distance_requires_adjacent_sibling_lines() {
        let bounds = |x_min, y_min, x_max, y_max| PdfRect {
            x_min,
            y_min,
            x_max,
            y_max,
        };
        let caption = bounds(304.866, 347.080, 539.714, 355.987);
        let lines = [
            (
                "5 training and evaluation runs. The scores are average F 1",
                bounds(304.866, 358.876, 539.219, 368.638),
            ),
            (
                "score of the three named entity classes. The columns show",
                bounds(304.866, 370.991, 539.714, 379.898),
            ),
            (
                "FastText, ELMo, and the difference between them",
                bounds(304.866, 382.229, 539.717, 391.853),
            ),
            ("F T )).", bounds(304.866, 394.742, 329.544, 403.589)),
            ("Language", bounds(310.844, 418.712, 350.127, 427.619)),
        ];
        assert!(431.065 - caption.y_max > CAPTION_DISTANCE);
        let extended = continuation_bounds(&lines, caption);
        assert_eq!(extended.y_max, 403.589);
        assert!(431.065 - extended.y_max < CAPTION_DISTANCE);
        for (text, line) in [
            (
                "unrelated detached prose",
                bounds(304.866, 370.0, 500.0, 378.0),
            ),
            ("indented header", bounds(310.844, 358.0, 500.0, 366.0)),
            (
                "Table 5: another table",
                bounds(304.866, 358.0, 500.0, 366.0),
            ),
            (
                "Croatian 0.17 0.53 0.36",
                bounds(304.866, 358.0, 500.0, 366.0),
            ),
        ] {
            assert_eq!(continuation_bounds(&[(text, line)], caption), caption);
        }
    }

    fn page_from_lines(lines: &[(f64, f64, &str)]) -> PageText {
        let mut page = PageText {
            page: 4,
            width_points: 600.0,
            height_points: 800.0,
            text: String::new(),
            words: Vec::new(),
        };
        for &(x, y, line) in lines {
            let mut x = x;
            for (offset, token) in line.split_ascii_whitespace().enumerate() {
                if !page.text.is_empty() {
                    page.text.push(if offset == 0 { '\n' } else { ' ' });
                }
                let start = page.text.len();
                page.text.push_str(token);
                let width = 4.0 * token.len() as f64;
                page.words.push(TextWord {
                    range: start..page.text.len(),
                    bounds: PdfRect {
                        x_min: x,
                        y_min: y,
                        x_max: x + width,
                        y_max: y + 8.0,
                    },
                });
                x += width + 4.0;
            }
        }
        page
    }

    #[test]
    fn separated_numbered_groups_keep_values_and_reject_missing_declared_groups() {
        let mut lines = vec![
            (60.0, 65.0, "Table 1: Scores for Batch 1 through Batch 3."),
            (70.0, 100.0, "Model"),
            (252.0, 100.0, "Precision"),
            (382.0, 100.0, "Recall"),
        ];
        for (index, group) in ["Batch 1", "Batch 2", "Batch 3"].iter().enumerate() {
            let y = 125.0 + 65.0 * index as f64;
            lines.extend([
                (278.0, y, *group),
                (70.0, y + 20.0, "Atlas"),
                (270.0, y + 20.0, "0.88"),
                (390.0, y + 20.0, "0.84"),
                (70.0, y + 40.0, "Birch"),
                (270.0, y + 40.0, "0.91"),
                (390.0, y + 40.0, "0.92"),
            ]);
        }
        let tables = page_from_lines(&lines).tables();
        let [table] = tables.as_slice() else {
            panic!("expected one table, found {tables:?}");
        };
        let grid = table.grid.as_ref().unwrap();
        assert!(table.row_extent_complete && grid.numeric_headers_unambiguous);
        assert_eq!(grid.rows.len(), 6);
        assert_eq!(grid.row_groups[1].rows, 2..4);
        assert!(
            table.text[grid.row_groups[1].label.clone()]
                .split_whitespace()
                .eq(["Batch", "2"])
        );
        assert_eq!(&table.text[grid.rows[2][2].clone().unwrap()], "0.84");

        lines.truncate(lines.len() - 7);
        assert!(page_from_lines(&lines).tables().iter().all(|table| {
            !table.row_extent_complete
                || table
                    .grid
                    .as_ref()
                    .is_none_or(|grid| grid.row_groups.is_empty())
        }));
    }

    #[test]
    fn full_row_extent_rejects_skipped_runs_missing_rows_and_page_end() {
        let base = [
            (72.0, 80.0, "Table 1. Gain measurements"),
            (90.0, 120.0, "Board"),
            (420.0, 120.0, "Gain"),
            (90.0, 140.0, "Falcon A"),
            (430.0, 140.0, "10"),
            (90.0, 160.0, "Falcon B"),
            (430.0, 160.0, "30"),
            (90.0, 180.0, "Falcon C"),
            (430.0, 180.0, "30"),
            (72.0, 240.0, "Only the stated trial is claimed."),
        ];
        let complete = page_from_lines(&base);
        let original = complete.tables().remove(0);
        assert!(original.row_extent_complete);
        for extra in [
            vec![(90.0, 260.0, "Falcon D"), (430.0, 260.0, "99")],
            vec![(90.0, 540.0, "Falcon D"), (430.0, 540.0, "00")],
            vec![(90.0, 200.0, "Falcon D")],
            vec![(90.0, 200.0, "Falcon D"), (434.0, 200.0, "?")],
            vec![(90.0, 200.0, "Falcon D"), (430.0, 200.0, "?")],
            vec![(90.0, 260.0, "Figure 2: rival row"), (430.0, 260.0, "99")],
            vec![(430.0, 540.0, "99")],
            vec![(72.0, 210.0, "Continued on next page")],
        ] {
            let mut lines = base.to_vec();
            lines.extend(extra.iter().copied());
            let table = page_from_lines(&lines).tables().remove(0);
            assert!(!table.row_extent_complete, "unaccounted row: {extra:?}");
            assert_eq!(table.text, original.text);
            assert_eq!(table.grid, original.grid);
        }
        let mut missing = base.to_vec();
        missing.extend([(90.0, 200.0, "Falcon D"), (426.0, 200.0, "N/A")]);
        let missing_table = page_from_lines(&missing).tables().remove(0);
        // An explicitly recovered N/A row is geometrically complete; callers
        // must still reject unknown values for whole-column numeric extrema.
        assert!(missing_table.row_extent_complete);
        assert!(missing_table.text.contains("N/A"));
        let mut bottom = page_from_lines(&base);
        bottom.height_points = 250.0;
        assert!(!bottom.tables()[0].row_extent_complete);
        let mut continued = base;
        continued[0].2 = "Table 1. Gain measurements continued";
        assert!(!page_from_lines(&continued).tables()[0].row_extent_complete);
    }

    #[test]
    fn unrelated_prose_and_captioned_axes_are_not_missing_table_rows() {
        let lines = [
            (90.0, 30.0, "0.5"),
            (90.0, 42.0, "0.4"),
            (430.0, 54.0, "99"),
            (72.0, 68.0, "Figure 2: A separate plotted experiment."),
            (
                90.0,
                90.0,
                "This adjacent left aligned paragraph stretches across the numeric column without separated table cells.",
            ),
            (
                90.0,
                102.0,
                "The measured values are described elsewhere in this ordinary paragraph with a continuous line of text.",
            ),
            (90.0, 114.0, "Short ending."),
            (72.0, 150.0, "Table 1. Gain measurements"),
            (90.0, 180.0, "Board"),
            (420.0, 180.0, "Gain"),
            (90.0, 200.0, "Falcon A"),
            (430.0, 200.0, "10"),
            (90.0, 220.0, "Falcon B"),
            (430.0, 220.0, "30"),
            (90.0, 240.0, "Falcon C"),
            (430.0, 240.0, "30"),
        ];
        let table = page_from_lines(&lines).tables().remove(0);
        assert!(table.row_extent_complete);
        let without_boundary: Vec<_> = lines
            .into_iter()
            .filter(|(_, _, text)| !text.starts_with("Figure"))
            .collect();
        assert!(!page_from_lines(&without_boundary).tables()[0].row_extent_complete);
    }

    #[test]
    fn explicit_parts_keep_forty_rows_but_still_veto_skipped_rows() {
        for part in [1, 2] {
            let caption = format!("Table 8. Complete record, part {part} of 2 (continued).");
            let labels: Vec<_> = (1..=40)
                .map(|n| format!("Node{:03}", n + (part - 1) * 40))
                .collect();
            let values: Vec<_> = (1..=40).map(|n| n.to_string()).collect();
            let mut lines = vec![
                (72.0, 80.0, caption.as_str()),
                (90.0, 120.0, "Node"),
                (430.0, 120.0, "Score"),
            ];
            for (index, (label, value)) in labels.iter().zip(&values).enumerate() {
                let y = 140.0 + index as f64 * 12.0;
                lines.push((90.0, y, label));
                lines.push((450.0 - 4.0 * value.len() as f64, y, value));
            }
            let table = page_from_lines(&lines).tables().remove(0);
            assert_eq!(table.grid.as_ref().unwrap().rows.len(), 40);
            assert!(table.part_row_extent_complete);
            assert!(!table.row_extent_complete);
            // A visible row separated from the chosen contiguous run cannot
            // disappear merely because this is a declared multipart table.
            lines.extend([(90.0, 680.0, "Omitted node"), (438.0, 680.0, "999")]);
            let omitted = page_from_lines(&lines).tables().remove(0);
            assert_eq!(omitted.grid.as_ref().unwrap().rows.len(), 40);
            assert!(!omitted.part_row_extent_complete);
            assert!(!omitted.row_extent_complete);
        }
    }

    #[test]
    fn short_single_column_parts_require_explicit_sequence_and_aligned_header() {
        for count in [1, 2] {
            let mut lines = vec![
                (72.0, 80.0, "Table 8. Score record (Part 2 of 2)."),
                (90.0, 120.0, "Node"),
                (430.0, 120.0, "Score"),
                (90.0, 140.0, "Node080"),
                (438.0, 140.0, "999"),
            ];
            if count == 2 {
                lines.extend([(90.0, 160.0, "Node079"), (442.0, 160.0, "79")]);
            }
            let table = page_from_lines(&lines).tables().remove(0);
            assert_eq!(table.grid.as_ref().unwrap().rows.len(), count);
            assert!(table.grid.as_ref().unwrap().numeric_headers_unambiguous);
            assert!(table.part_row_extent_complete);
            assert!(!table.row_extent_complete);
            let mut ordinary = lines.clone();
            ordinary[0].2 = "Table 8. Score record.";
            assert!(page_from_lines(&ordinary).tables().is_empty());
            let mut misaligned = lines.clone();
            misaligned[2].0 = 400.0;
            assert!(page_from_lines(&misaligned).tables().is_empty());
            lines.extend([(90.0, 240.0, "Skipped node"), (438.0, 240.0, "888")]);
            let omitted = page_from_lines(&lines).tables().remove(0);
            assert_eq!(omitted.grid.as_ref().unwrap().rows.len(), count);
            assert!(!omitted.part_row_extent_complete);
            assert!(!omitted.row_extent_complete);
        }
        let multi = page_from_lines(&[
            (72.0, 80.0, "Table 8. Record, part 2 of 2."),
            (90.0, 120.0, "Node"),
            (400.0, 120.0, "Score"),
            (480.0, 120.0, "Cost"),
            (90.0, 140.0, "Node080"),
            (408.0, 140.0, "999"),
            (488.0, 140.0, "888"),
        ]);
        assert!(multi.tables().is_empty());
    }

    #[test]
    fn single_metric_header_can_cover_right_aligned_values_off_center() {
        let lines = [
            (72.0, 80.0, "Table 8. Score record (Part 2 of 2)."),
            (90.0, 120.0, "Node"),
            (365.0, 120.0, "Score (points)"),
            (90.0, 140.0, "Node001"),
            (416.0, 140.0, "1"),
            (90.0, 160.0, "Node002"),
            (400.0, 160.0, "2.345"),
        ];
        let table = page_from_lines(&lines).tables().remove(0);
        let grid = table.grid.unwrap();
        assert_eq!(grid.headers[0], ["Node"]);
        assert_eq!(
            grid.headers[1][0].split_whitespace().collect::<Vec<_>>(),
            ["Score", "(points)"]
        );
        assert_eq!(grid.rows.len(), 2);
        assert!(table.part_row_extent_complete);
        let mut disjoint = lines;
        disjoint[2].0 = 300.0;
        assert!(page_from_lines(&disjoint).tables().is_empty());
    }

    #[test]
    fn reassembles_column_major_numbers_without_joining_adjacent_prose() {
        let mut lines = Vec::new();
        for row in 0..6 {
            let y = 40.0 + 12.0 * row as f64;
            lines.push((
                40.0,
                y,
                "Adjacent prose in a separate physical column, with a 4.2 numeral.",
            ));
            lines.push((
                325.0,
                300.0 + 12.0 * row as f64,
                "Text in the right hand reading column.",
            ));
        }
        lines.extend([
            (325.0, 52.0, "Small model"),
            (325.0, 64.0, "Large model"),
            (450.0, 40.0, "DE"),
            (450.0, 52.0, "60.1"),
            (450.0, 64.0, "70.2"),
            (500.0, 40.0, "FR"),
            (500.0, 52.0, "61.4"),
            (500.0, 64.0, "71.3"),
            (325.0, 84.0, "Table 3: Baseline scores by language."),
        ]);
        let page = page_from_lines(&lines);
        let (table, rest) = page
            .tables()
            .into_iter()
            .next()
            .map(|t| (t.text, page.text.clone()))
            .unwrap();
        assert!(rest.contains("70.2\nFR"));
        assert!(table.contains("Table 3: Baseline scores by language."));
        assert!(table.lines().any(|line| {
            line.split_whitespace()
                .eq(["Large", "model", "70.2", "71.3"])
        }));
        assert!(
            table
                .lines()
                .any(|line| line.split_whitespace().eq(["DE", "FR"]))
        );
        assert!(!table.contains("Adjacent prose"));
    }

    #[test]
    fn exact_grid_spans_preserve_labels_missing_values_and_utf8() {
        let page = page_from_lines(&[
            (40.0, 40.0, "Language"),
            (240.0, 40.0, "First"),
            (300.0, 40.0, "Second"),
            (360.0, 40.0, "Third"),
            (40.0, 52.0, "Lietuvių model"),
            (240.0, 52.0, "0.74"),
            (300.0, 52.0, "N/A"),
            (360.0, 52.0, "0.75"),
            (40.0, 64.0, "Other model"),
            (240.0, 64.0, "0.62"),
            (300.0, 64.0, "0.82"),
            (360.0, 64.0, "0.83"),
            (40.0, 84.0, "Table 5: Scores."),
        ]);
        let tables = page.tables();
        let table = &tables[0];
        let grid = table.grid.as_ref().unwrap();
        assert!(grid.numeric_headers_unambiguous);
        assert_eq!(
            grid.headers,
            vec![
                vec!["Language"],
                vec!["First"],
                vec!["Second"],
                vec!["Third"]
            ]
        );
        let visible = grid.rows[0]
            .iter()
            .map(|r| r.as_ref().map(|r| &table.text[r.clone()]))
            .collect::<Vec<_>>();
        assert_eq!(
            visible,
            vec![
                Some("Lietuvių  model"),
                Some("0.74"),
                Some("N/A"),
                Some("0.75")
            ]
        );
    }

    #[test]
    fn shared_upper_metric_is_safe_but_repeated_subgroups_are_not() {
        for (upper, safe) in [
            (vec![(240.0, 28.0, "Shared metric heading")], true),
            (
                vec![(240.0, 28.0, "GroupA"), (300.0, 28.0, "GroupB")],
                false,
            ),
        ] {
            let mut lines = upper;
            lines.extend([
                (40.0, 40.0, "Algorithm"),
                (240.0, 40.0, "Average"),
                (300.0, 40.0, "Deviation"),
                (40.0, 52.0, "First model"),
                (240.0, 52.0, "0.62"),
                (300.0, 52.0, "0.82"),
                (40.0, 64.0, "Second model"),
                (240.0, 64.0, "0.72"),
                (300.0, 64.0, "0.92"),
                (40.0, 84.0, "Table 5: Scores."),
            ]);
            let tables = page_from_lines(&lines).tables();
            let grid = tables[0].grid.as_ref().unwrap();
            assert_eq!(grid.headers[0], vec!["Algorithm"]);
            assert_eq!(grid.numeric_headers_unambiguous, safe);
        }
    }

    #[test]
    fn single_numeric_column_requires_three_rows_and_separate_header() {
        for (count, header, expected) in [(3, true, true), (2, true, false), (3, false, false)] {
            let mut lines = vec![(40.0, 104.0, "Table 2: Measurements.")];
            if header {
                lines.extend([(40.0, 40.0, "Board"), (240.0, 40.0, "Gain")]);
            }
            for index in 0..count {
                let y = 52.0 + index as f64 * 12.0;
                lines.extend([(40.0, y, "Falcon"), (240.0, y, "10")]);
            }
            let tables = page_from_lines(&lines).tables();
            assert_eq!(!tables.is_empty(), expected);
            if expected {
                let grid = tables[0].grid.as_ref().unwrap();
                assert_eq!(grid.headers, vec![vec!["Board"], vec!["Gain"]]);
                assert!(grid.numeric_headers_unambiguous);
                assert_eq!(grid.rows.len(), 3);
            }
        }
    }

    #[test]
    fn single_column_missing_values_are_witnesses_not_numeric_support() {
        for (missing_y, missing_x, numeric_count, expected) in [
            (52.0, 236.0, 3, true),
            (76.0, 236.0, 3, true),
            (100.0, 236.0, 3, true),
            (76.0, 236.0, 2, false),
            (76.0, 280.0, 3, false),
        ] {
            let mut lines = vec![
                (40.0, 40.0, "Board"),
                (240.0, 40.0, "Gain"),
                (40.0, 120.0, "Table 2: Measurements."),
            ];
            let mut used = 0;
            for y in [52.0, 64.0, 76.0, 88.0, 100.0] {
                if y == missing_y {
                    lines.extend([(40.0, y, "Missing board"), (missing_x, y, "N/A")]);
                } else if used < numeric_count {
                    lines.extend([(40.0, y, "Known board"), (240.0, y, "10")]);
                    used += 1;
                }
            }
            let tables = page_from_lines(&lines).tables();
            assert_eq!(!tables.is_empty(), expected);
            if expected {
                let table = &tables[0];
                let grid = table.grid.as_ref().unwrap();
                assert_eq!(grid.rows.len(), 4);
                assert!(grid.rows.iter().any(|row| {
                    row[1]
                        .as_ref()
                        .is_some_and(|range| &table.text[range.clone()] == "N/A")
                }));
            }
        }
    }

    #[test]
    fn leaves_prose_and_unaligned_numeric_lists_alone() {
        let page = page_from_lines(&[
            (40.0, 40.0, "Table 3 shows the scores below."),
            (40.0, 52.0, "Unrelated prose has 2 and 4.5 observations."),
            (40.0, 64.0, "Other prose includes 0.73 and 14 results."),
            (40.0, 85.0, "Table 4: These scores are discussed below."),
            (40.0, 96.0, "Unrelated prose 0.5 and 1.6."),
            (40.0, 108.0, "More unrelated and unaligned 9.5 and 6.5."),
        ]);
        assert!(page.tables().is_empty());
    }
}
