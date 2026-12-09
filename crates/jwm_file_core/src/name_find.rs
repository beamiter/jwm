//! Find names in an existing immutable directory snapshot without touching the filesystem.
use crate::{
    Cancellation, FileEntry, ListError, display_contains, display_native_name, fold_display_query,
    native_display::is_plain_display_ascii,
};

/// One short, local name query. This is not a glob, path, command, or index.
pub struct NameQuery(String);

impl NameQuery {
    pub const MAX_BYTES: usize = 1024;

    pub fn parse(input: &str) -> Option<Self> {
        let text = input.trim();
        if text.is_empty() || text.len() > Self::MAX_BYTES {
            return None;
        }
        Some(Self(fold_display_query(text)))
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
        self.0.len() > previous.0.len() && self.0.starts_with(&previous.0)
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
            let name = entry.name.as_encoded_bytes();
            // Normal ASCII names need no allocation or display escaping.
            // Match the escaped row label for Unicode, backslashes and
            // control characters, with no path decoding or shell syntax.
            let found = if self.0.is_ascii() && is_plain_display_ascii(name) {
                ascii_contains(name, self.0.as_bytes())
            } else {
                let label = display_native_name(&entry.name).to_lowercase();
                display_contains(&label, &self.0)
            };
            if found {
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
                narrow.matching_rows_within(&entries, &prior, &cancel).unwrap(),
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
                        narrow.matching_rows_within(
                            black_box(&entries),
                            black_box(&prior),
                            &cancel,
                        )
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
