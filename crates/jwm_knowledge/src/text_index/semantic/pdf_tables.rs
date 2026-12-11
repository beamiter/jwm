//! Bounded, version-checked table evidence with its own page-local byte ranges.

mod category_parts;
mod multipart;
pub(super) use category_parts::{has_part_marker, read as read_category_parts, report_matches};
pub(super) use multipart::read as read_multipart;

use super::{CHUNK_BYTES, SemanticPart, TextIndexError, check_active};
use jwm_content_index::english_question_evidence;
use jwm_file_core::{Cancellation, PreviewSource};
use jwm_pdf::{PageText, PdfDocument, PdfError, PdfRect, TableText};
use std::{
    cmp::Reverse,
    ops::Range,
    time::{Duration, Instant},
};

const TABLE_PAGES_PER_SOURCE: usize = 3;
const TABLE_INSPECTION_TIME: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Focus {
    Ordinary,
    Table,
    Number(u32),
    Multiple,
}

impl Focus {
    pub fn parse(query: &str) -> Self {
        let mut tokens = query
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|token| !token.is_empty())
            .peekable();
        let mut focus = if query.contains("表格") {
            Self::Table
        } else {
            Self::Ordinary
        };
        while let Some(token) = tokens.next() {
            if token.eq_ignore_ascii_case("tables") || token == "各表" {
                return Self::Multiple;
            }
            if !(token.eq_ignore_ascii_case("table") || matches!(token, "表" | "表格")) {
                continue;
            }
            let Some(number) = tokens.peek().and_then(|next| next.parse::<u32>().ok()) else {
                if focus == Self::Ordinary {
                    focus = Self::Table;
                }
                continue;
            };
            if matches!(focus, Self::Number(previous) if previous != number) {
                return Self::Multiple;
            }
            focus = Self::Number(number);
        }
        for (offset, marker) in query.match_indices('表') {
            let suffix = query[offset + marker.len()..]
                .trim_start_matches('格')
                .trim_start();
            let digits = suffix
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(suffix.len());
            if let Ok(number) = suffix[..digits].parse::<u32>() {
                if matches!(focus, Self::Number(previous) if previous != number) {
                    return Self::Multiple;
                }
                focus = Self::Number(number);
            }
        }
        focus
    }

    pub fn number(self) -> Option<u32> {
        match self {
            Self::Number(number) => Some(number),
            _ => None,
        }
    }

    pub fn prefers_table(self, on_primary_page: bool) -> bool {
        matches!(self, Self::Number(_)) || (self == Self::Table && on_primary_page)
    }
}

pub(super) struct Selection<'a> {
    pub terms: &'a [String],
    pub english: bool,
    pub focus: Focus,
    pub primary_page: Option<u32>,
    pub minimum: usize,
}

pub(super) fn open(
    source: &PreviewSource,
    retired: &impl Fn() -> bool,
) -> Result<PdfDocument, PdfError> {
    let document = PdfDocument::open(source.clone_input()?, retired)?;
    if document.version() != source.version() {
        return Err(PdfError::SourceChanged);
    }
    Ok(document)
}

pub(super) fn map_pdf_error(error: PdfError) -> TextIndexError {
    match error {
        PdfError::Cancelled => TextIndexError::Cancelled,
        PdfError::SourceChanged => TextIndexError::HitExpired,
        other => TextIndexError::Catalog(Box::new(other)),
    }
}

pub(super) fn has_continued_table(text: &str, number: u32) -> bool {
    let words: Vec<_> = text
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let continued = |word: &str| {
        ["continued", "continuation", "cont"]
            .iter()
            .any(|marker| word.eq_ignore_ascii_case(marker))
    };
    let table = |first: &str, second: &str| {
        first.eq_ignore_ascii_case("table") && second.parse::<u32>().ok() == Some(number)
    };
    if words.windows(3).any(|phrase| {
        (table(phrase[0], phrase[1]) && continued(phrase[2]))
            || (continued(phrase[0]) && table(phrase[1], phrase[2]))
    }) || words.windows(4).any(|phrase| {
        continued(phrase[0])
            && matches!(phrase[1].to_ascii_lowercase().as_str(), "from" | "of")
            && table(phrase[2], phrase[3])
    }) || text.lines().any(|line| {
        let mut words = line
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty());
        let (Some(first), Some(second)) = (words.next(), words.next()) else {
            return false;
        };
        table(first, second) && words.take(5).any(continued)
    }) {
        return true;
    }
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    compact.contains(&format!("表{number}续"))
        || compact
            .match_indices(&format!("续表{number}"))
            .any(|(at, label)| {
                !compact[at + label.len()..].starts_with(|ch: char| ch.is_ascii_digit())
            })
}

pub(super) fn reread(
    source: &PreviewSource,
    page: u32,
    table: u32,
    range: Range<usize>,
    cancel: &Cancellation,
) -> Result<String, TextIndexError> {
    read_table(source, page, table, cancel)?
        .1
        .text
        .get(range)
        .map(str::to_owned)
        .ok_or(TextIndexError::HitExpired)
}

pub(super) fn read_table(
    source: &PreviewSource,
    page: u32,
    table: u32,
    cancel: &Cancellation,
) -> Result<(PageText, TableText), TextIndexError> {
    let retired = || cancel.check().is_err();
    let document = open(source, &retired).map_err(map_pdf_error)?;
    let page = document
        .extract_page(page, &retired)
        .map_err(map_pdf_error)?;
    let table = page
        .tables()
        .into_iter()
        .nth(table as usize)
        .ok_or(TextIndexError::HitExpired)?;
    document.verify().map_err(map_pdf_error)?;
    check_active(cancel)?;
    Ok((page, table))
}

pub(super) struct NamedTable {
    pub page: u32,
    pub ordinal: u32,
    pub view: TableText,
    pub caption: Option<(Range<usize>, String)>,
}

/// Recover both explicitly numbered tables from one pinned PDF. The catalog
/// supplies a bounded list of physical pages with matching visible captions.
pub(super) fn read_pair(
    source: &PreviewSource,
    pages: &[u32],
    numbers: [u32; 2],
    cancel: &Cancellation,
) -> Result<Option<[NamedTable; 2]>, TextIndexError> {
    if pages.is_empty() || pages.len() > 2 * TABLE_PAGES_PER_SOURCE {
        return Ok(None);
    }
    let deadline = Instant::now() + TABLE_INSPECTION_TIME;
    let retired = || Instant::now() >= deadline || cancel.check().is_err();
    let document = match open(source, &retired) {
        Ok(document) => document,
        Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
        Err(_) => {
            check_active(cancel)?;
            return Ok(None);
        }
    };
    let mut found = [None, None];
    for &physical in pages {
        if retired() {
            check_active(cancel)?;
            return Ok(None);
        }
        let page = match document.extract_page(physical, &retired) {
            Ok(page) => page,
            Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
            Err(_) => {
                check_active(cancel)?;
                return Ok(None);
            }
        };
        for (ordinal, view) in page.tables().into_iter().enumerate() {
            let Some(index) = numbers.iter().position(|number| *number == view.number) else {
                continue;
            };
            // Repeated captions can be separate tables or continuations. A
            // numbered reference alone cannot select one of them.
            if found[index].is_some() || view.text.len() > CHUNK_BYTES {
                return Ok(None);
            }
            let caption = caption_extension(&page, &view)
                .map(|range| (range.clone(), page.text[range].to_owned()));
            found[index] = Some(NamedTable {
                page: physical,
                ordinal: ordinal as u32,
                view,
                caption,
            });
        }
    }
    document.verify().map_err(map_pdf_error)?;
    check_active(cancel)?;
    Ok(match found {
        [Some(left), Some(right)] => Some([left, right]),
        _ => None,
    })
}

/// Identify the contiguous, same-column paragraph of a table caption.
/// Use only original page characters so a qualifier can be cited independently.
pub(super) fn caption_extension(page: &PageText, table: &TableText) -> Option<Range<usize>> {
    let title = table.text.lines().next()?;
    let mut offset = 0;
    let mut words = page.words.iter().peekable();
    let mut caption = None::<(Range<usize>, PdfRect, f64)>;
    for line in page.text.split_inclusive('\n') {
        let end = offset + line.len();
        let mut bounds = None::<PdfRect>;
        while let Some(word) = words.next_if(|word| word.range.start < end) {
            let next = word.bounds;
            bounds = Some(match bounds {
                None => next,
                Some(previous) => PdfRect {
                    x_min: previous.x_min.min(next.x_min),
                    y_min: previous.y_min.min(next.y_min),
                    x_max: previous.x_max.max(next.x_max),
                    y_max: previous.y_max.max(next.y_max),
                },
            });
        }
        if let Some((range, first, last_bottom)) = caption.as_mut() {
            let Some(bounds) = bounds else { break };
            let gap = bounds.y_min - *last_bottom;
            let height = first.y_max - first.y_min;
            if !(0.0..=4.8).contains(&gap)
                || (bounds.x_min - first.x_min).abs() > 3.0
                || bounds.x_max > first.x_max + 12.0
                || ((bounds.y_max - bounds.y_min) - height).abs() > height * 0.25
                || jwm_pdf::has_table_caption(line, None)
                || end - range.start > 600
            {
                break;
            }
            range.end = end;
            *last_bottom = bounds.y_max;
        } else if line.trim() == title
            && let Some(bounds) = bounds
            && ((table.bounds.y_max - bounds.y_max).abs() < 1.0
                || (table.bounds.y_min - bounds.y_min).abs() < 1.0)
            && bounds.x_min >= table.bounds.x_min - 0.5
            && bounds.x_max <= table.bounds.x_max + 0.5
        {
            caption = Some((offset..end, bounds, bounds.y_max));
        }
        offset = end;
    }
    let (range, _, _) = caption?;
    let text = page.text.get(range.clone())?.trim_end();
    // A standalone table title already participates in the row text.
    (text.lines().nth(1).is_some()).then_some(range.start..range.start + text.len())
}

pub(super) struct BestTable {
    pub part: SemanticPart,
    pub text: String,
    pub matched_terms: usize,
    pub caption: Option<(SemanticPart, String)>,
}

pub(super) fn best(
    source: &PreviewSource,
    pages: &[(Reverse<usize>, Reverse<usize>, u32)],
    selection: Selection<'_>,
    cancel: &Cancellation,
) -> Result<Option<BestTable>, TextIndexError> {
    if pages.is_empty() {
        return Ok(None);
    }
    let deadline = Instant::now() + TABLE_INSPECTION_TIME;
    let retired = || Instant::now() >= deadline || cancel.check().is_err();
    let document = match open(source, &retired) {
        Ok(document) => document,
        Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
        Err(_) => {
            check_active(cancel)?;
            return Ok(None);
        }
    };
    let mut best = None::<BestTable>;
    for &(_, _, physical) in pages.iter().take(TABLE_PAGES_PER_SOURCE) {
        if retired() {
            break;
        }
        let page = match document.extract_page(physical, &retired) {
            Ok(page) => page,
            Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
            Err(_) => continue,
        };
        for (table, view) in page.tables().into_iter().enumerate() {
            check_active(cancel)?;
            if selection
                .focus
                .number()
                .is_some_and(|number| number != view.number)
            {
                continue;
            }
            if selection.focus == Focus::Ordinary {
                let Some(caption) = view.text.lines().next() else {
                    continue;
                };
                if coverage(caption, &selection, cancel)? < 2 {
                    continue;
                }
            }
            for range in row_ranges(&view.text) {
                let text = &view.text[range.clone()];
                let count = coverage(text, &selection, cancel)?;
                if count > 0
                    && best
                        .as_ref()
                        .is_none_or(|prior| count > prior.matched_terms)
                {
                    let part = SemanticPart::PdfTable {
                        page: physical,
                        table: table as u32,
                        byte_range: range,
                    };
                    let caption = if selection.focus == Focus::Ordinary {
                        caption_extension(&page, &view).map(|range| {
                            let caption = page.text[range.clone()].to_owned();
                            (
                                SemanticPart::Pdf {
                                    page: physical,
                                    byte_range: range,
                                },
                                caption,
                            )
                        })
                    } else {
                        None
                    };
                    best = Some(BestTable {
                        part,
                        text: text.to_owned(),
                        matched_terms: count,
                        caption,
                    });
                }
            }
        }
        if best.as_ref().is_some_and(|table| {
            table.matched_terms >= selection.minimum
                && table.part.page() == selection.primary_page
                && selection.focus.prefers_table(true)
        }) {
            break;
        }
    }
    document.verify().map_err(map_pdf_error)?;
    check_active(cancel)?;
    Ok(best)
}

fn coverage(
    text: &str,
    selection: &Selection<'_>,
    cancel: &Cancellation,
) -> Result<usize, TextIndexError> {
    if selection.english {
        let matches = english_question_evidence(text, selection.terms, cancel);
        check_active(cancel)?;
        let mut matched: Vec<_> = matches?.into_iter().map(|item| item.term).collect();
        matched.sort_unstable();
        matched.dedup();
        Ok(matched.len())
    } else {
        let folded = text.to_lowercase();
        Ok(selection
            .terms
            .iter()
            .filter(|term| folded.contains(term.as_str()))
            .count())
    }
}

fn row_ranges(text: &str) -> Vec<Range<usize>> {
    if text.len() <= CHUNK_BYTES {
        return std::iter::once(0..text.len()).collect();
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        if end + line.len() - start > CHUNK_BYTES {
            if end > start {
                ranges.push(start..end);
            }
            start = end;
        }
        end += line.len();
        if end - start > CHUNK_BYTES {
            start = end;
        }
    }
    if end > start {
        ranges.push(start..end);
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::{Focus, has_continued_table};

    #[test]
    fn distinguishes_an_explicit_table_number_from_multiple_tables_or_prose() {
        assert_eq!(Focus::parse("What changes in Table 3?"), Focus::Number(3));
        assert_eq!(Focus::parse("请对照表3的数值"), Focus::Number(3));
        assert_eq!(Focus::parse("表格中的数值是多少"), Focus::Table);
        assert_eq!(
            Focus::parse("Compare Table 3 with Table 4"),
            Focus::Multiple
        );
        assert_eq!(
            Focus::parse("Compare table 3 and table 3 again"),
            Focus::Number(3)
        );
        assert_eq!(Focus::parse("What is a veritable row?"), Focus::Ordinary);
    }

    #[test]
    fn distinguishes_continuations_from_other_tables() {
        for text in [
            "Table 01 (continued)",
            "Table 1 results continued",
            "Continued from\nTable 1",
            "续表 1",
        ] {
            assert!(has_continued_table(text, 1), "{text}");
        }
        for text in [
            "Table 1: Accuracy by language",
            "Table 11 (continued)",
            "续表 11",
        ] {
            assert!(!has_continued_table(text, 1), "{text}");
        }
    }
}
