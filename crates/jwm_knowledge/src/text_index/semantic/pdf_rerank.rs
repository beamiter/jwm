//! Bounded PDF candidates for a caller-selected local evidence ranker.

use super::{
    EvidenceLocator, Kind, SemanticIndex, SemanticPart, SpaceId, Store, TextHit, TextIndexError,
    check_active,
};
use jwm_file_core::Cancellation;
use rusqlite::{Connection, params};
use std::{collections::HashSet, ops::Range};

const DOCUMENTS: usize = 8;
const PASSAGES_PER_DOCUMENT: usize = 7;
const GLOBAL_PASSAGES: usize = 24;
const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;
const WINDOW_SIZES: [usize; 2] = [700, 1050];

const COMMON_WORDS: &str = "about after and are before being can could did does doing during each for from had has have how into its may more most much must none off once only onto out over per should some than that the their them then there these they this those through thus under use used using very was were what when where which while who why will with within without would yet";

pub(crate) struct RerankCandidate {
    pub document: usize,
    pub location: EvidenceLocator,
    pub text: String,
}

struct Window<'a> {
    document: usize,
    page: u32,
    range: Range<usize>,
    text: &'a str,
}

impl SemanticIndex<'_> {
    pub(crate) fn pdf_rerank_candidates(
        &self,
        store: &Store,
        space: SpaceId,
        query: &str,
        hits: &[TextHit],
        cancel: &Cancellation,
    ) -> Result<Vec<RerankCandidate>, TextIndexError> {
        let terms = terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let (authorization, _) = store.root_authorization(space)?;
        let mut seen = HashSet::new();
        let mut remaining = MAX_SCAN_BYTES;
        let mut documents = Vec::new();
        for hit in hits.iter().filter(|hit| hit.kind() == Kind::Pdf) {
            check_active(cancel)?;
            if !seen.insert(hit.path()) {
                continue;
            }
            let source = self.0.confirm(store, space, hit, cancel)?;
            let limit = remaining.min(super::super::TEXT_BODY_INDEX_BYTES);
            let (pages, clipped) = self.source_parts_with_limit(hit, &source, limit, cancel)?;
            if limit < super::super::TEXT_BODY_INDEX_BYTES && clipped {
                return Ok(Vec::new());
            }
            remaining -= pages.iter().map(|(_, text)| text.len()).sum::<usize>();
            documents.push((hit, pages));
            if documents.len() == DOCUMENTS {
                break;
            }
        }

        let mut windows = Vec::new();
        let mut first_windows = vec![None; documents.len()];
        for (doc, (_, pages)) in documents.iter().enumerate() {
            for (page, text) in pages {
                check_active(cancel)?;
                let mut seen_ranges = HashSet::new();
                for width in WINDOW_SIZES {
                    for range in window_ranges(text, width) {
                        if seen_ranges.insert(range.clone()) {
                            first_windows[doc].get_or_insert(windows.len());
                            windows.push(Window {
                                document: doc,
                                page: *page,
                                text: &text[range.clone()],
                                range,
                            });
                        }
                    }
                }
            }
        }
        if windows.is_empty() {
            return Ok(Vec::new());
        }
        let selected = select_windows(&windows, &first_windows, &terms, cancel)?;
        let mut candidates = Vec::with_capacity(selected.len());
        for index in selected {
            let window = &windows[index];
            let (hit, _) = &documents[window.document];
            let location = EvidenceLocator::new(
                space,
                authorization,
                hit,
                SemanticPart::Pdf {
                    page: window.page,
                    byte_range: window.range.clone(),
                },
            )?;
            candidates.push(RerankCandidate {
                document: window.document,
                location,
                text: window.text.to_owned(),
            });
        }
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(candidates)
    }
}

fn terms(query: &str) -> Vec<String> {
    let common: HashSet<_> = COMMON_WORDS.split_ascii_whitespace().collect();
    let mut seen = HashSet::new();
    query
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2 && !common.contains(word))
        .filter(|word| seen.insert(word.to_string()))
        .map(str::to_owned)
        .collect()
}

fn window_ranges(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = text.ceil_char_boundary((start + width).min(text.len()));
        if let Some(space) =
            text[end..text.floor_char_boundary((end + 65).min(text.len()))].find(' ')
        {
            end += space;
        }
        if start != 0
            && let Some(space) =
                text[start..text.floor_char_boundary((start + 56).min(text.len()))].find(' ')
        {
            start += space + 1;
        }
        let raw = &text[start..end];
        let snippet = raw.trim();
        if snippet.len() >= 80 {
            let first = start + raw.len() - raw.trim_start().len();
            ranges.push(first..first + snippet.len());
        }
        if end == text.len() {
            break;
        }
        start = text.ceil_char_boundary((start + width / 2).min(text.len()));
    }
    ranges
}

fn select_windows(
    windows: &[Window<'_>],
    first_windows: &[Option<usize>],
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Vec<usize>, TextIndexError> {
    let mut db = Connection::open_in_memory().map_err(catalog)?;
    db.execute_batch("CREATE VIRTUAL TABLE chunks USING fts5(text, tokenize='porter unicode61')")
        .map_err(catalog)?;
    let tx = db.transaction().map_err(catalog)?;
    {
        let mut insert = tx
            .prepare("INSERT INTO chunks(rowid, text) VALUES (?1, ?2)")
            .map_err(catalog)?;
        for (index, window) in windows.iter().enumerate() {
            check_active(cancel)?;
            insert
                .execute(params![index as i64 + 1, window.text])
                .map_err(catalog)?;
        }
    }
    tx.commit().map_err(catalog)?;
    let query = terms
        .iter()
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut stmt = db
        .prepare("SELECT rowid FROM chunks WHERE chunks MATCH ?1 ORDER BY bm25(chunks), rowid")
        .map_err(catalog)?;
    let mut rows = stmt.query([query]).map_err(catalog)?;
    let mut selected = Vec::new();
    let mut local = vec![Vec::new(); first_windows.len()];
    let mut complete = 0;
    while let Some(row) = rows.next().map_err(catalog)? {
        check_active(cancel)?;
        let index = row.get::<_, u32>(0).map_err(catalog)? as usize - 1;
        if selected.len() < GLOBAL_PASSAGES {
            selected.push(index);
        }
        let document = windows[index].document;
        if local[document].len() < PASSAGES_PER_DOCUMENT {
            local[document].push(index);
            if local[document].len() == PASSAGES_PER_DOCUMENT {
                complete += 1;
            }
        }
        if selected.len() == GLOBAL_PASSAGES && complete == local.len() {
            break;
        }
    }
    for (mut rows, first) in local.into_iter().zip(first_windows) {
        if rows.is_empty() {
            rows.extend(first);
        }
        selected.extend(rows);
    }
    let mut seen = HashSet::new();
    selected.retain(|row| seen.insert(*row));
    Ok(selected)
}

fn catalog(error: rusqlite::Error) -> TextIndexError {
    TextIndexError::Catalog(Box::new(error))
}
