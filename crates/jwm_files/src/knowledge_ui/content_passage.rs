//! Map body-search matches back to original source bytes.

use std::ops::Range;

pub(super) struct QuestionLine {
    count: usize,
    strongest: Range<usize>,
    span: Range<usize>,
}

impl QuestionLine {
    pub fn score(&self) -> (usize, usize) {
        (self.count, self.strongest.len())
    }

    pub fn range_with_context(&self, limit: usize) -> Range<usize> {
        if self.span.len() <= limit {
            self.span.clone()
        } else {
            self.strongest.clone()
        }
    }
}

pub(super) fn question_line(
    folded: &str,
    terms: &[String],
    mut mark_term: impl FnMut(usize),
) -> Option<QuestionLine> {
    let mut count = 0;
    let mut first = usize::MAX;
    let mut last = 0;
    let strongest = terms
        .iter()
        .enumerate()
        .filter_map(|(index, term)| {
            let start = folded.find(term)?;
            let end = start + term.len();
            count += 1;
            first = first.min(start);
            last = last.max(end);
            mark_term(index);
            Some(start..end)
        })
        .max_by_key(|range| (range.len(), std::cmp::Reverse(range.start)))?;
    Some(QuestionLine {
        count,
        strongest,
        span: first..last,
    })
}

// Lowercasing can expand one original character into multiple code points.
// Select that whole original character even if the query matched only part of it.
pub(super) fn raw_range(line: &str, matched: Range<usize>) -> Option<Range<usize>> {
    if line.is_ascii() {
        return Some(matched);
    }
    let mut offset = 0;
    let mut start = None;
    for (raw, ch) in line.char_indices() {
        offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        if offset > matched.start {
            let start = *start.get_or_insert(raw);
            if offset >= matched.end {
                return Some(start..raw + ch.len_utf8());
            }
        }
    }
    None
}
