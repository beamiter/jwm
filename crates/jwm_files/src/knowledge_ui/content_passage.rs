//! Match locations in the UTF-8 bytes read by federated body search.

use gtk4::glib::{self, ChecksumType};
use std::ops::Range;

pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Match {
    pub line: usize,
    pub snippet: String,
    pub rank: u8,
    bytes: Range<usize>,
    digest: glib::GString,
}

pub(super) struct Query {
    needle: String,
    case_sensitive: bool,
    terms: Option<Vec<String>>,
}

impl Query {
    pub fn new(query: &str, case_sensitive: bool) -> Self {
        Self {
            needle: if case_sensitive {
                query.to_owned()
            } else {
                query.to_lowercase()
            },
            case_sensitive,
            terms: if case_sensitive
                || jwm_knowledge::text_index::search_text(query)
                    .is_ok_and(|text| text.trim() != query.trim())
            {
                None
            } else {
                jwm_knowledge::text_index::search_question_terms(query)
                    .ok()
                    .flatten()
            },
        }
    }

    pub fn find(&self, text: &str) -> Option<Match> {
        if self.needle.is_empty() || text.len() > MAX_BYTES {
            return None;
        }
        let mut offset = 0;
        let mut best = None;
        let mut covered = vec![false; self.terms.as_ref().map_or(0, Vec::len)];
        for (index, input) in text.split_inclusive('\n').enumerate() {
            let line = input
                .strip_suffix('\n')
                .map_or(input, |line| line.strip_suffix('\r').unwrap_or(line));
            let folded;
            let searched = if self.case_sensitive {
                line
            } else {
                folded = line.to_lowercase();
                &folded
            };
            if let Some(start) = searched.find(&self.needle) {
                let range = start..start + self.needle.len();
                let range = if self.case_sensitive {
                    range
                } else {
                    raw_range(line, range)?
                };
                return Match::at(text, line, index + 1, offset, range, 0);
            }
            if let Some(terms) = &self.terms
                && let Some(matched) =
                    question_line(searched, terms, |number| covered[number] = true)
                && best
                    .as_ref()
                    .is_none_or(|(score, _, _, _, _)| matched.score() > *score)
            {
                let range = raw_range(line, matched.range_with_context(512))?;
                best = Some((matched.score(), index + 1, offset, line, range));
            }
            offset += input.len();
        }
        let terms = self.terms.as_ref()?;
        let matches = covered.iter().filter(|matched| **matched).count();
        if matches == 0 {
            return None;
        }
        let (_, number, offset, line, range) = best?;
        Match::at(
            text,
            line,
            number,
            offset,
            range,
            (terms.len() - matches + 1).min(255) as u8,
        )
    }
}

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

pub(super) enum Preview {
    Verified(Excerpt),
    Changed,
}

pub(super) struct Excerpt {
    pub line: usize,
    pub context: String,
    pub selection: Range<i32>,
}

impl Match {
    #[cfg(test)]
    pub fn find(text: &str, needle: &str, case_sensitive: bool) -> Option<Self> {
        Query::new(needle, case_sensitive).find(text)
    }

    fn at(
        text: &str,
        line: &str,
        number: usize,
        offset: usize,
        range: Range<usize>,
        rank: u8,
    ) -> Option<Self> {
        if text
            .bytes()
            .any(|byte| (byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t')) || byte == 0x7f)
        {
            return None;
        }
        let bounds = context_bounds(line, &range, 120);
        Some(Self {
            line: number,
            snippet: format!(
                "{}{}{}",
                if bounds.start == 0 { "" } else { "…" },
                line[bounds.clone()].trim(),
                if bounds.end == line.len() { "" } else { "…" },
            ),
            rank,
            bytes: offset + range.start..offset + range.end,
            digest: digest(text.as_bytes())?,
        })
    }

    pub fn preview(&self, bytes: &[u8]) -> Preview {
        if bytes.len() > MAX_BYTES || digest(bytes).as_ref() != Some(&self.digest) {
            return Preview::Changed;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Preview::Changed;
        };
        let bounds = context_bounds(text, &self.bytes, 1200);
        let start = text[bounds.start..self.bytes.start].chars().count() as i32;
        let length = text[self.bytes.clone()].chars().count() as i32;
        Preview::Verified(Excerpt {
            line: self.line,
            context: text[bounds].to_owned(),
            selection: start..start + length,
        })
    }
}

fn digest(bytes: &[u8]) -> Option<glib::GString> {
    glib::compute_checksum_for_data(ChecksumType::Sha256, bytes)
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

fn context_bounds(text: &str, matched: &Range<usize>, padding: usize) -> Range<usize> {
    let mut start = matched.start.saturating_sub(padding);
    let mut end = (matched.end + padding).min(text.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_questions_rank_term_coverage_and_reveal_the_best_verified_line() {
        let query = Query::new(
            "How does a journal recover committed transactions after a crash?",
            false,
        );
        let complete =
            "Journal overview\r\nA journal can recover committed transactions after a crash.\r\n";
        let partial = "Transactions are recorded in the journal.\n";
        let narrow = "The journal is archived.\n";
        let best = query.find(complete).unwrap();
        assert_eq!(best.line, 2);
        assert!(
            query
                .find("How does a journal recover committed transactions after a crash?")
                .unwrap()
                .rank
                < best.rank
        );
        assert!(best.rank < query.find(partial).unwrap().rank);
        assert!(query.find(partial).unwrap().rank < query.find(narrow).unwrap().rank);
        assert!(query.find("Unrelated material.\n").is_none());
        let Preview::Verified(excerpt) = best.preview(complete.as_bytes()) else {
            panic!("verified body")
        };
        let selected: String = excerpt
            .context
            .chars()
            .skip(excerpt.selection.start as usize)
            .take(excerpt.selection.len())
            .collect();
        assert_eq!(
            selected,
            "journal can recover committed transactions after a crash"
        );
        assert!(matches!(best.preview(partial.as_bytes()), Preview::Changed));
        assert!(
            Query::new("journal recover transactions", false)
                .find(complete)
                .is_none()
        );
        assert!(
            Query::new(
                "How does a journal recover committed transactions after a crash?",
                true
            )
            .find(complete)
            .is_none()
        );
        assert!(Query::new("Journal", true).find(complete).is_some());
        assert!(Query::new("journal", true).find("Journal\n").is_none());
        assert!(
            Query::new("type:log How does a journal recover transactions?", false)
                .find(complete)
                .is_none()
        );
    }

    #[test]
    fn chinese_question_matches_deep_utf8_evidence_with_exact_byte_validation() {
        let prefix = "前置内容\r\n".repeat(12_000);
        let source = format!("{prefix}意外掉电后系统通过写前日志恢复事务。\r\n");
        let query = Query::new("程序意外掉电后如何恢复事务？", false);
        let hit = query.find(&source).unwrap();
        assert_eq!(hit.line, 12_001);
        assert!(hit.snippet.contains("写前日志恢复事务"));
        let Preview::Verified(excerpt) = hit.preview(source.as_bytes()) else {
            panic!("verified Chinese body")
        };
        let selection: String = excerpt
            .context
            .chars()
            .skip(excerpt.selection.start as usize)
            .take(excerpt.selection.len())
            .collect();
        assert!(selection.contains("恢复事务"));
        assert!(matches!(
            hit.preview(format!("{source}变化").as_bytes()),
            Preview::Changed
        ));
        assert!(query.find(&format!("{source}\0")).is_none());
        assert!(query.find(&"a".repeat(MAX_BYTES + 1)).is_none());
    }

    #[test]
    fn result_reveals_utf8_match_beyond_prefix_and_rejects_revised_bytes() {
        let prefix = "前置内容\r\n".repeat(12_000);
        let source = format!("{prefix}<p>中文 İSTANBUL 步态评测</p>\r\n其他</html>");
        assert!(prefix.len() > jwm_file_core::TEXT_PREVIEW_LIMIT);
        let hit = Match::find(&source, "i\u{307}stanbul 步态", false).unwrap();
        assert_eq!(hit.line, 12_001);
        assert!(hit.snippet.contains("İSTANBUL 步态"));
        let Preview::Verified(Excerpt {
            context, selection, ..
        }) = hit.preview(source.as_bytes())
        else {
            panic!("unchanged content should resolve to the matched source characters");
        };
        let found: String = context
            .chars()
            .skip(selection.start as usize)
            .take(selection.len())
            .collect();
        assert_eq!(found, "İSTANBUL 步态");
        let edited = source.replace("其他", "新版");
        assert!(matches!(hit.preview(edited.as_bytes()), Preview::Changed));
        assert!(Match::find(&source, "istanbul", true).is_none());
    }
}
