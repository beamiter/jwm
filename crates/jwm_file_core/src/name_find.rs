//! Find names in an existing immutable directory snapshot without touching the filesystem.
use std::ffi::OsStr;

use crate::{
    Cancellation, FileEntry, ListError, display_contains, fold_display_query,
    native_display::{fold_display_name, is_plain_display_ascii},
};

/// One short, local name query. This is not a glob, path, command, or index.
pub struct NameQuery {
    needle: String,
    conditions: Vec<Condition>,
    requires_non_ascii: bool,
}

struct Condition {
    needle: String,
    excluded: bool,
}

/// Position of the query's anchor in a matching display name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameMatch {
    Prefix,
    Substring,
}

impl NameQuery {
    pub const MAX_BYTES: usize = 1024;

    fn literal(text: &str) -> Self {
        Self::new(text, Vec::new())
    }

    fn new(text: &str, conditions: Vec<Condition>) -> Self {
        let needle = fold_display_query(text);
        // Check positive terms after folding. For example, K folds to k.
        let requires_non_ascii = !needle.is_ascii()
            || conditions
                .iter()
                .any(|term| !term.excluded && !term.needle.is_ascii());
        Self {
            needle,
            conditions,
            requires_non_ascii,
        }
    }

    /// Match one literal even when it starts with a search prefix.
    pub fn parse(input: &str) -> Option<Self> {
        let text = input.trim();
        if text.is_empty() || text.len() > Self::MAX_BYTES {
            return None;
        }
        Some(Self::literal(text))
    }

    /// Opt in to an unordered combination with `all:` or `组合：`. The first
    /// word is required. Subsequent words starting with a minus exclude.
    /// `literal:` or `原文：` quotes the rest, including a reserved prefix.
    /// Return the original spelling of the longest positive word alongside
    /// the matcher so the recursive index can narrow candidates with FTS.
    /// The caller controls trimming (the recursive field preserves spaces).
    pub fn parse_search(input: &str) -> Option<(&str, Self)> {
        if input.is_empty() || input.len() > Self::MAX_BYTES || input.contains('\0') {
            return None;
        }
        let Some((prefix, rest)) = input.split_once([':', '：']) else {
            return Some((input, Self::literal(input)));
        };
        if prefix.eq_ignore_ascii_case("literal") || prefix == "原文" {
            let text = if rest.is_empty() { input } else { rest };
            return Some((text, Self::literal(text)));
        }
        if !prefix.eq_ignore_ascii_case("all") && prefix != "组合" {
            return Some((input, Self::literal(input)));
        }
        let mut words = rest.split_whitespace();
        let Some(mut anchor) = words.next() else {
            return Some((input, Self::literal(input)));
        };
        let mut longest = anchor.chars().count();
        let mut conditions = Vec::new();
        for word in words {
            let negative = word.strip_prefix('-').filter(|s| !s.is_empty());
            let mut needle = negative.unwrap_or(word);
            let length = needle.chars().count();
            if negative.is_none() && length > longest {
                longest = length;
                std::mem::swap(&mut anchor, &mut needle);
            }
            conditions.push(Condition {
                needle: fold_display_query(needle),
                excluded: negative.is_some(),
            });
        }
        Some((anchor, Self::new(anchor, conditions)))
    }

    pub fn has_conditions(&self) -> bool {
        !self.conditions.is_empty()
    }

    /// Match only the basename. The fast path avoids allocating a label
    /// per condition, and all conditions share the same escaped spelling.
    pub fn matches_name(&self, name: &OsStr) -> bool {
        self.classify_name(name).is_some()
    }

    /// Prefer prefix matches in quick navigation while using exactly the
    /// same display escapes and Unicode folding as a regular folder search.
    pub fn classify_name(&self, name: &OsStr) -> Option<NameMatch> {
        let bytes = name.as_encoded_bytes();
        if self.requires_non_ascii {
            // Even escaped ASCII names only produce ASCII display text.
            if bytes.is_ascii() {
                return None;
            }
        } else if is_plain_display_ascii(bytes) {
            let offset = bytes
                .windows(self.needle.len())
                .position(|candidate| candidate.eq_ignore_ascii_case(self.needle.as_bytes()))?;
            return self
                .conditions
                .iter()
                .all(|term| ascii_contains(bytes, term.needle.as_bytes()) != term.excluded)
                .then_some(if offset == 0 {
                    NameMatch::Prefix
                } else {
                    NameMatch::Substring
                });
        }
        let label = fold_display_name(name);
        (display_contains(&label, &self.needle)
            && self
                .conditions
                .iter()
                .all(|term| display_contains(&label, &term.needle) != term.excluded))
        .then(|| {
            if label.starts_with(&self.needle) {
                NameMatch::Prefix
            } else {
                NameMatch::Substring
            }
        })
    }

    /// Returns indices in the same order as the snapshot. This never opens,
    /// changes or filters underlying rows; consumers must check the snapshot
    /// generation before using any index as a selection.
    pub fn matching_rows(
        &self,
        entries: &[FileEntry],
        cancel: &Cancellation,
    ) -> Result<Vec<usize>, ListError> {
        self.match_candidates(entries.iter().enumerate(), cancel)
    }

    /// Whether every match for this query also matched the previous query.
    pub fn refines(&self, previous: &Self) -> bool {
        // Extending a negative condition may bring old matches back.
        !self.has_conditions()
            && !previous.has_conditions()
            && self.needle.len() > previous.needle.len()
            && self.needle.starts_with(&previous.needle)
    }

    /// Recheck the ordered matches of a broader query on the exact same snapshot.
    pub fn matching_rows_within(
        &self,
        entries: &[FileEntry],
        candidates: &[usize],
        cancel: &Cancellation,
    ) -> Result<Vec<usize>, ListError> {
        if candidates.last().is_some_and(|last| *last >= entries.len()) {
            return self.matching_rows(entries, cancel);
        }
        self.match_candidates(
            candidates
                .iter()
                .filter_map(|&index| entries.get(index).map(|entry| (index, entry))),
            cancel,
        )
    }

    fn match_candidates<'a>(
        &self,
        entries: impl Iterator<Item = (usize, &'a FileEntry)>,
        cancel: &Cancellation,
    ) -> Result<Vec<usize>, ListError> {
        cancel.check()?;
        let mut matched = Vec::new();
        for (visited, (index, entry)) in entries.enumerate() {
            if visited.is_multiple_of(128) {
                cancel.check()?;
            }
            if self.matches_name(&entry.name) {
                matched.push(index);
            }
        }
        cancel.check()?;
        Ok(matched)
    }
}

fn ascii_contains(name: &[u8], query: &[u8]) -> bool {
    name.windows(query.len())
        .any(|candidate| candidate.eq_ignore_ascii_case(query))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileKind, Location};
    use std::{ffi::OsString, path::PathBuf};

    fn entry(name: impl Into<OsString>) -> FileEntry {
        let name = name.into();
        FileEntry {
            location: Location::Local(PathBuf::from(&name)),
            name,
            kind: FileKind::Regular,
            identity: None,
            bytes: None,
            modified: None,
        }
    }

    #[test]
    fn prefix_and_substring_classification_preserves_display_escapes_and_conditions() {
        use NameMatch::{Prefix, Substring};
        use std::os::unix::ffi::OsStrExt;

        for (text, name, expected) in [
            ("cargo", "Cargo.toml", Some(Prefix)),
            ("toml", "Cargo.toml", Some(Substring)),
            ("K", "Kit", Some(Prefix)),
            ("预算", "年度预算", Some(Substring)),
            ("'", "'quoted'", Some(Prefix)),
            (r"\x80", r"raw-\x80", None),
            ("all:report -tmp", "report.tmp", None),
            ("all:report .txt", "old-report.txt", Some(Substring)),
        ] {
            let (_, query) = NameQuery::parse_search(text).unwrap();
            assert_eq!(query.classify_name(OsStr::new(name)), expected, "{text}");
        }
        let raw = NameQuery::parse(r"\x80").unwrap();
        assert_eq!(
            raw.classify_name(OsStr::from_bytes(b"raw-\x80")),
            Some(Substring)
        );
    }

    #[test]
    fn returns_original_indices_for_literal_unicode_and_escaped_names() {
        let entries = [
            entry("Alpha.txt"),
            entry("unrelated"),
            entry("half ALPHA note"),
            entry("École"),
            entry("line\n.txt"),
            entry("[globs?]"),
        ];
        let cancel = Cancellation::default();
        for (query, expected) in [
            (" alpha ", &[0, 2][..]),
            ("ÉCOLE", &[3][..]),
            ("\\n.txt", &[4][..]),
            ("[globs?]", &[5][..]),
            ("missing", &[][..]),
        ] {
            let rows = NameQuery::parse(query)
                .unwrap()
                .matching_rows(&entries, &cancel)
                .unwrap();
            assert_eq!(rows, expected);
        }
    }

    #[test]
    fn combined_search_requires_all_terms_and_quotes_reserved_prefixes() {
        let entries = [
            entry("2026-预算-final.PDF"),
            entry("预算-草稿 2026.pdf"),
            entry("2026-final.pdf"),
            entry("all:2026 预算"),
            entry("literal:2026"),
        ];
        for (text, expected) in [
            ("组合：预算 2026 -草稿", &[0, 3][..]),
            ("ALL: 2026 预算 -草稿 .pdf", &[0][..]),
            ("all：预算 2026", &[0, 1, 3][..]),
            ("literal:all:2026 预算", &[3][..]),
            ("原文：literal:2026", &[4][..]),
            ("2026 预算", &[3][..]),
            ("组合：", &[][..]),
        ] {
            let (_, query) = NameQuery::parse_search(text).unwrap();
            assert_eq!(
                query
                    .matching_rows(&entries, &Cancellation::default())
                    .unwrap(),
                expected,
                "{text}"
            );
        }
        assert!(
            NameQuery::parse_search(&format!("all:{}", "a".repeat(NameQuery::MAX_BYTES))).is_none()
        );
        let (word, broad) = NameQuery::parse_search("all: 预算 2026 -草").unwrap();
        assert_eq!(word, "2026");
        let (_, changed) = NameQuery::parse_search("all: 预算 2026 -草地").unwrap();
        assert!(!changed.refines(&broad));
        assert!(changed.matches_name(&entries[1].name));
        assert!(!broad.matches_name(&entries[1].name));
    }

    #[test]
    fn only_required_non_ascii_terms_after_folding_rule_out_ascii_names() {
        let entries = [
            entry("BOOK.txt"),
            entry("booK\\.TXT"),
            entry("book-预算.txt"),
            entry("book-草稿.txt"),
            entry("booK.txt"),
        ];
        for (text, expected) in [
            ("预算", &[2][..]),
            ("ALL: book 预算", &[2][..]),
            ("组合：预算 book", &[2][..]),
            ("ALL: book -草稿", &[0, 1, 2, 4][..]),
            ("ALL: booK .txt", &[0, 1, 2, 3, 4][..]),
            ("ALL: .txt -K", &[][..]),
        ] {
            let (_, query) = NameQuery::parse_search(text).unwrap();
            assert_eq!(
                query
                    .matching_rows(&entries, &Cancellation::default())
                    .unwrap(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn combined_search_preserves_native_escape_boundaries_in_every_position() {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"Invoice-\x80.txt");
        let literal = OsStr::new(r"Invoice-\x80.txt");
        for (text, accepts_raw) in [
            (r"all: invoice \x80", true),
            (r"all: \x80 invoice", true),
            (r"all: invoice -\x80", false),
            (r"all: invoice \\x80", false),
        ] {
            let (_, query) = NameQuery::parse_search(text).unwrap();
            assert_eq!(query.matches_name(raw), accepts_raw, "{text}");
            assert_eq!(query.matches_name(literal), !accepts_raw, "{text}");
        }
    }

    #[test]
    fn snapshot_query_cancels_and_does_not_cap_visible_match_positions() {
        let entries: Vec<_> = (0..100_000)
            .map(|index| entry(format!("record-{index:06}")))
            .collect();
        let cancel = Cancellation::default();
        let query = NameQuery::parse("record-099999").unwrap();
        assert_eq!(query.matching_rows(&entries, &cancel).unwrap(), [99_999]);
        let all = NameQuery::parse("record-")
            .unwrap()
            .matching_rows(&entries, &cancel)
            .unwrap();
        assert_eq!(all.len(), entries.len());
        assert_eq!(all.last(), Some(&99_999));
        cancel.cancel();
        assert!(matches!(
            query.matching_rows(&entries, &cancel),
            Err(ListError::Cancelled)
        ));
        assert!(NameQuery::parse("  ").is_none());
        assert!(NameQuery::parse(&"a".repeat(NameQuery::MAX_BYTES + 1)).is_none());
    }

    #[test]
    fn refined_matches_equal_full_scan_for_unicode_escapes_and_empty_results() {
        let entries = [
            entry("Record é-000"),
            entry("T records"),
            entry("Record É-001"),
            entry("right\\hand"),
            entry("line\n.txt"),
        ];
        let cancel = Cancellation::default();
        for (broad, narrow) in [
            ("record", "RECORD É"),
            ("record é", "record é-001"),
            (r"\n", r"\n.txt"),
            ("absent", "absent longer"),
        ] {
            let broad = NameQuery::parse(broad).unwrap();
            let narrow = NameQuery::parse(narrow).unwrap();
            assert!(narrow.refines(&broad));
            let prior = broad.matching_rows(&entries, &cancel).unwrap();
            assert_eq!(
                narrow
                    .matching_rows_within(&entries, &prior, &cancel)
                    .unwrap(),
                narrow.matching_rows(&entries, &cancel).unwrap()
            );
        }
        let narrow = NameQuery::parse("record").unwrap();
        let broad = NameQuery::parse("unrelated").unwrap();
        assert!(!narrow.refines(&broad));
        assert!(!narrow.refines(&narrow));
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            narrow.matching_rows_within(&entries, &[], &cancelled),
            Err(ListError::Cancelled)
        ));
    }

    #[test]
    #[ignore = "release-only same-process benchmark; reports timing, no fixed bound"]
    fn name_query_refinement_benchmark() {
        use std::{hint::black_box, time::Instant};

        for count in [100_000, 1_000_000] {
            let entries: Vec<_> = (0..count)
                .map(|index| {
                    entry(if index % 10_000 == 0 {
                        format!("review-report-{index:07}-独立.txt")
                    } else {
                        format!("workspace-{index:07}-ordinary.txt")
                    })
                })
                .collect();
            let cancel = Cancellation::default();
            let broad = NameQuery::parse("review-report-").unwrap();
            let narrow = NameQuery::parse("review-report-0000000").unwrap();
            assert!(narrow.refines(&broad));
            let begin = Instant::now();
            let prior = broad.matching_rows(&entries, &cancel).unwrap();
            let broad_ns = begin.elapsed().as_nanos();
            let expected = narrow.matching_rows(&entries, &cancel).unwrap();
            assert_eq!(expected, [0]);
            assert_eq!(prior.len(), count / 10_000);
            for pair in 0..32 {
                let sample = |restricted: bool| {
                    let start = Instant::now();
                    let result = if restricted {
                        narrow.matching_rows_within(black_box(&entries), black_box(&prior), &cancel)
                    } else {
                        narrow.matching_rows(black_box(&entries), &cancel)
                    }
                    .unwrap();
                    let elapsed = start.elapsed().as_nanos();
                    assert_eq!(result, expected);
                    elapsed
                };
                let (full, subset) = if pair % 2 == 0 {
                    (sample(false), sample(true))
                } else {
                    let subset = sample(true);
                    (sample(false), subset)
                };
                println!(
                    "name-query-refinement entries={count} candidates={} pair={pair} broad_ns={broad_ns} full_ns={full} subset_ns={subset}",
                    prior.len()
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn queries_search_literal_display_escapes_without_decoding_native_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let entries = [
            entry(std::ffi::OsStr::from_bytes(b"raw-\x80.txt")),
            entry("raw-�.txt"),
            entry(r"raw-\x80.txt"),
            entry("line\n.txt"),
            entry(r"line\n.txt"),
            entry("quo'te\".txt"),
            entry(std::ffi::OsStr::from_bytes(b"raw-\\\x80.txt")),
            entry(r"raw-\\x80.txt"),
        ];
        for (query, expected) in [
            (r"raw-\x80.txt", &[0][..]),
            (r"raw-\\x80.txt", &[2][..]),
            ("�", &[1][..]),
            // Escape-led queries must begin at a complete display escape.
            // A preceding escaped slash contributes two characters.
            (r"\X80", &[0, 6][..]),
            (r"\\x80", &[2, 7][..]),
            (r"line\n.txt", &[3][..]),
            (r"line\\n.txt", &[4][..]),
            (r"\n.txt", &[3][..]),
            (r#"quo\'te\".txt"#, &[5][..]),
        ] {
            let matches = NameQuery::parse(query)
                .unwrap()
                .matching_rows(&entries, &Cancellation::default())
                .unwrap();
            assert_eq!(matches, expected, "{query}");
        }
    }
}
