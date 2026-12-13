//! Confirmed column reading views for PDFs whose canonical rows interleave prose.

use super::{
    EvidenceLocator, SemanticIndex, SemanticPart, SpaceId, Store, TextIndexError, check_active,
    pdf_tables,
};
use jwm_content_core::FileVersion;
use jwm_content_index::english_question_evidence_batch;
use jwm_file_core::{Cancellation, PreviewSource};
use jwm_pdf::{ColumnText, PdfError};
use std::{
    collections::VecDeque,
    ops::Range,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_PAGES: usize = 2;
const INSPECTION_TIME: Duration = Duration::from_millis(900);
const COLUMN_CONTEXT_BYTES: usize = 192;
const MAX_DECLINED_PAGES: usize = 64;
// Remember only negative geometry results, never extracted text. Citation
// readback still reconstructs the recorded column from the current source.
static DECLINED_PAGES: Mutex<VecDeque<(FileVersion, u32)>> = Mutex::new(VecDeque::new());

struct SelectedWindow<'a> {
    index: usize,
    page: u32,
    range: &'a Range<usize>,
    text: &'a str,
    end_limit: usize,
}

pub(super) fn reread(
    source: &PreviewSource,
    page: u32,
    column: u32,
    range: Range<usize>,
    cancel: &Cancellation,
) -> Result<String, TextIndexError> {
    let retired = || cancel.check().is_err();
    let document = pdf_tables::open(source, &retired).map_err(pdf_tables::map_pdf_error)?;
    let rendered = document
        .extract_page(page, &retired)
        .map_err(pdf_tables::map_pdf_error)?;
    let text = rendered
        .reading_columns()
        .into_iter()
        .find(|candidate| candidate.column == column)
        .and_then(|candidate| candidate.text.get(range).map(str::to_owned))
        .ok_or(TextIndexError::HitExpired)?;
    document.verify().map_err(pdf_tables::map_pdf_error)?;
    check_active(cancel)?;
    Ok(text)
}

impl SemanticIndex<'_> {
    /// Substitute one interleaved passage on the first source with a strongly
    /// supported column view. Its slot and byte allocation stay the same.
    pub(crate) fn prefer_pdf_column(
        &self,
        store: &Store,
        space: SpaceId,
        question: &str,
        terms: &[String],
        passages: &[(&EvidenceLocator, &str)],
        cancel: &Cancellation,
    ) -> Result<Option<(usize, EvidenceLocator, String)>, TextIndexError> {
        let Some((anchor, _)) = passages.first() else {
            return Ok(None);
        };
        if !matches!(anchor.part(), SemanticPart::Pdf { .. })
            || terms.len() < 2
            || pdf_tables::Focus::parse(question) != pdf_tables::Focus::Ordinary
            || passages
                .iter()
                .any(|(location, _)| location.part().table_index().is_some())
        {
            return Ok(None);
        }
        let same_source = |other: &EvidenceLocator| {
            anchor.root_path() == other.root_path()
                && anchor.relative_path() == other.relative_path()
                && anchor.version_key() == other.version_key()
        };
        let mut eligible = Vec::new();
        let mut pages = Vec::new();
        for (index, (location, text)) in passages.iter().enumerate() {
            let SemanticPart::Pdf { page, byte_range } = location.part() else {
                continue;
            };
            if !same_source(location) || (!pages.contains(page) && pages.len() == MAX_PAGES) {
                continue;
            }
            let neighbors = passages
                .iter()
                .enumerate()
                .filter(|(other_index, (other, _))| {
                    *other_index != index
                        && same_source(other)
                        && other.part().page() == Some(*page)
                })
                .map(|(_, (other, _))| other.part().byte_range());
            let mut end_limit = usize::MAX;
            for neighbor in neighbors {
                if neighbor.start >= byte_range.end {
                    end_limit = end_limit.min(neighbor.start);
                } else if neighbor.end > byte_range.start {
                    end_limit = 0;
                    break;
                }
            }
            if end_limit < byte_range.end {
                continue;
            }
            if !pages.contains(page) {
                pages.push(*page);
            }
            eligible.push(SelectedWindow {
                index,
                page: *page,
                range: byte_range,
                text,
                end_limit,
            });
        }
        if eligible.is_empty() {
            return Ok(None);
        }
        let (authorization, hit) = self.located_hit(store, space, anchor, cancel)?;
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let version = source.version();
        if let Ok(declined) = DECLINED_PAGES.lock() {
            pages.retain(|page| !declined.contains(&(version, *page)));
        }
        if pages.is_empty() {
            return Ok(None);
        }
        let deadline = Instant::now() + INSPECTION_TIME;
        let retired = || cancel.check().is_err() || Instant::now() >= deadline;
        let document = match recover_optional(pdf_tables::open(&source, &retired), cancel)? {
            Some(document) => document,
            None => return Ok(None),
        };
        let mut batch = match pages.as_slice() {
            [first, second] if first.abs_diff(*second) == 1 => recover_optional(
                document.extract_pages((*first).min(*second), (*first).max(*second), &retired),
                cancel,
            )?
            .unwrap_or_default(),
            _ => Vec::new(),
        };
        let mut best = None;
        let mut declined = Vec::new();
        for physical_page in pages {
            check_active(cancel)?;
            if retired() {
                break;
            }
            let page = match batch.iter().position(|page| page.page == physical_page) {
                Some(position) => batch.swap_remove(position),
                None => {
                    let Some(page) =
                        recover_optional(document.extract_page(physical_page, &retired), cancel)?
                    else {
                        continue;
                    };
                    page
                }
            };
            let columns = page.reading_columns();
            if columns.is_empty() {
                declined.push((version, physical_page));
                continue;
            }
            for window in eligible
                .iter()
                .filter(|window| window.page == physical_page)
            {
                if page.text.get(window.range.clone()) != Some(window.text) {
                    return Err(TextIndexError::HitExpired);
                }
                if !interleaved(&columns, window.range) {
                    continue;
                }
                let Some((key, column, byte_range, text)) =
                    choose_column(&columns, window, terms, cancel)?
                else {
                    continue;
                };
                if best
                    .as_ref()
                    .is_none_or(|(previous, _, _, _)| key > *previous)
                {
                    let locator = EvidenceLocator::new(
                        space,
                        authorization,
                        &hit,
                        SemanticPart::PdfColumn {
                            page: physical_page,
                            column,
                            byte_range,
                        },
                    )?;
                    best = Some((key, window.index, locator, text.to_owned()));
                }
            }
        }
        document.verify().map_err(pdf_tables::map_pdf_error)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        check_active(cancel)?;
        if let Ok(mut recent) = DECLINED_PAGES.lock() {
            for entry in declined {
                if !recent.contains(&entry) {
                    if recent.len() == MAX_DECLINED_PAGES {
                        recent.pop_front();
                    }
                    recent.push_back(entry);
                }
            }
        }
        Ok(best.map(|(_, index, locator, text)| (index, locator, text)))
    }
}

fn recover_optional<T>(
    result: Result<T, PdfError>,
    cancel: &Cancellation,
) -> Result<Option<T>, TextIndexError> {
    check_active(cancel)?;
    match result {
        Ok(value) => Ok(Some(value)),
        Err(PdfError::SourceChanged) => Err(TextIndexError::HitExpired),
        Err(_) => Ok(None),
    }
}

fn interleaved(columns: &[ColumnText], original: &Range<usize>) -> bool {
    if columns.len() != 2 {
        return false;
    }
    let mut words = Vec::new();
    for column in columns {
        let mut count = 0;
        for word in &column.words {
            if original.start <= word.page_range.start && word.page_range.end <= original.end {
                words.push((word.page_range.start, column.column));
                count += 1;
            }
        }
        if count < 3 {
            return false;
        }
    }
    words.sort_unstable();
    words
        .windows(2)
        .filter(|pair| pair[0].1 != pair[1].1)
        .take(2)
        .count()
        == 2
}

fn projected_range(
    column: &ColumnText,
    original: &Range<usize>,
    budget: usize,
    page_end_limit: usize,
) -> Option<Range<usize>> {
    let mut covered = column.words.iter().filter(|word| {
        original.start <= word.page_range.start && word.page_range.end <= original.end
    });
    let initial = covered.next()?;
    let last = covered.next_back().unwrap_or(initial);
    let start = initial.text_range.start;
    let limit = (start + budget).min(last.text_range.end + COLUMN_CONTEXT_BYTES);
    let end = column
        .words
        .iter()
        .rev()
        .find(|word| {
            word.text_range.end <= limit
                && word.text_range.end >= last.text_range.end
                && word.page_range.end <= page_end_limit
        })?
        .text_range
        .end;
    Some(start..end)
}

type Relevance = (usize, usize);
type Candidate<'a> = (Relevance, u32, Range<usize>, &'a str);

fn choose_column<'a>(
    columns: &'a [ColumnText],
    window: &SelectedWindow<'_>,
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Option<Candidate<'a>>, TextIndexError> {
    let candidates: Vec<_> = columns
        .iter()
        .filter_map(|column| {
            let range = projected_range(column, window.range, window.text.len(), window.end_limit)?;
            Some((column.column, range.clone(), column.text.get(range)?))
        })
        .collect();
    let mut texts = vec![window.text];
    texts.extend(candidates.iter().map(|(_, _, text)| *text));
    let matches = english_question_evidence_batch(&texts, terms, cancel);
    check_active(cancel)?;
    let mut matches = matches?.into_iter();
    let baseline = matches
        .next()
        .map(|items| relevance(&items, terms.len()))
        .unwrap_or_default();
    let mut best: Option<Candidate<'_>> = None;
    let mut tied = false;
    for ((column, range, text), evidence) in candidates.into_iter().zip(matches) {
        let key = relevance(&evidence, terms.len());
        if key.0 < 2 || key.1 < baseline.1 {
            continue;
        }
        if best.as_ref().is_some_and(|(previous, ..)| *previous == key) {
            tied = true;
        } else if best.as_ref().is_none_or(|(previous, ..)| key > *previous) {
            best = Some((key, column, range, text));
            tied = false;
        }
    }
    Ok(if tied { None } else { best })
}

fn relevance(matches: &[jwm_content_index::EnglishQuestionMatch], terms: usize) -> Relevance {
    let mut seen = vec![false; terms];
    let mut most_local = 0;
    for (index, start) in matches.iter().enumerate() {
        seen.fill(false);
        for item in matches[index..]
            .iter()
            .take_while(|item| item.range.start < start.range.start + 240)
        {
            seen[item.term] = true;
        }
        most_local = most_local.max(seen.iter().filter(|found| **found).count());
    }
    seen.fill(false);
    for item in matches {
        seen[item.term] = true;
    }
    (most_local, seen.into_iter().filter(|found| *found).count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_pdf::{ColumnWord, PdfRect};

    fn lane(column: u32, offsets: &[usize]) -> ColumnText {
        ColumnText {
            page: 1,
            column,
            gutter: 20.0..30.0,
            text: "One two three".into(),
            words: offsets
                .iter()
                .zip([0..3, 4..7, 8..13])
                .map(|(&start, text_range)| ColumnWord {
                    page_range: start..start + text_range.len(),
                    text_range,
                    bounds: PdfRect {
                        x_min: 1.0,
                        x_max: 2.0,
                        y_min: 1.0,
                        y_max: 2.0,
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn changes_reading_order_only_when_both_lanes_are_interleaved() {
        assert!(!interleaved(
            &[lane(1, &[0, 4, 8]), lane(2, &[14, 18, 22])],
            &(0..27)
        ));
        assert!(interleaved(
            &[lane(1, &[0, 8, 16]), lane(2, &[4, 12, 22])],
            &(0..27)
        ));
        assert!(!interleaved(
            &[lane(1, &[0, 8, 16]), lane(2, &[4, 12, 22])],
            &(0..16)
        ));
    }

    #[test]
    fn column_context_stops_before_a_neighboring_page_excerpt() {
        let column = lane(2, &[4, 12, 22]);
        assert_eq!(projected_range(&column, &(0..17), 32, 22), Some(0..7));
        assert_eq!(projected_range(&column, &(0..17), 32, 27), Some(0..13));
    }
}
