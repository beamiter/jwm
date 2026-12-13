//! Compile once for the current search. Names use the same escaped spelling as the list.
use jwm_file_core::{Cancellation, FileEntry, ListError, display_native_name};

pub(super) struct Patterns {
    globs: Vec<Vec<char>>,
    case_sensitive: bool,
}

impl Patterns {
    pub(super) fn compile(text: &str, case_sensitive: bool) -> Option<Self> {
        let globs: Vec<_> = text
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if case_sensitive {
                    s.chars().collect()
                } else {
                    s.to_lowercase().chars().collect()
                }
            })
            .collect();
        (!globs.is_empty()).then_some(Self {
            globs,
            case_sensitive,
        })
    }

    fn matches(&self, mut name: String, scratch: &mut Vec<char>) -> bool {
        if !self.case_sensitive {
            if name.is_ascii() {
                name.make_ascii_lowercase();
            } else {
                name = name.to_lowercase();
            }
        }
        scratch.clear();
        scratch.extend(name.chars());
        self.globs.iter().any(|glob| glob_match(glob, scratch))
    }

    pub(super) fn scan(
        &self,
        entries: &[FileEntry],
        cancel: &Cancellation,
    ) -> Result<Matches, ListError> {
        let mut matches = Matches::default();
        let mut scratch = Vec::new();
        for (row, entry) in (0..u32::MAX).zip(entries) {
            cancel.check()?;
            if self.matches(display_native_name(&entry.name), &mut scratch) {
                matches.push(row);
            }
        }
        cancel.check()?;
        Ok(matches)
    }
}

/// A star always starts a wildcard, including when the filename itself contains '*'.
fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0, 0);
    let mut star = None;
    while ti < text.len() {
        match pattern.get(pi) {
            Some('*') => {
                pi += 1;
                star = Some((pi, ti));
            }
            Some(ch) if *ch == '?' || *ch == text[ti] => {
                pi += 1;
                ti += 1;
            }
            _ => {
                let Some((resume, consumed)) = star else {
                    return false;
                };
                pi = resume;
                ti = consumed + 1;
                star = Some((pi, ti));
            }
        }
    }
    pattern[pi..].iter().all(|ch| *ch == '*')
}

/// Inclusive runs keep a broad pattern such as "*" cheap to apply on GTK.
#[derive(Default)]
pub(super) struct Matches {
    pub(super) count: u32,
    pub(super) runs: Vec<(u32, u32)>,
}

impl Matches {
    fn push(&mut self, row: u32) {
        self.count += 1;
        if let Some((_, end)) = self.runs.last_mut()
            && *end + 1 == row
        {
            *end = row;
        } else {
            self.runs.push((row, row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{FileKind, Location};

    fn matches(pattern: &str, name: &str, case_sensitive: bool) -> bool {
        Patterns::compile(pattern, case_sensitive)
            .is_some_and(|p| p.matches(name.to_owned(), &mut Vec::new()))
    }

    #[test]
    fn glob_and_multi_pattern_matching_work_accurately() {
        assert!(matches("*.png", "Photo.PNG", false));
        assert!(!matches("*.png", "Photo.PNG", true));
        assert!(matches("test_??.rs", "test_01.rs", true));
        assert!(!matches("test_??.rs", "test_1.rs", true));
        assert!(matches("*.png, *.rs", "main.rs", false));
        assert!(matches("*.png; *.rs", "pic.png", false));
        assert!(!matches("*.png, *.rs", "notes.txt", false));
        assert!(!matches("   , ; ", "notes.txt", false));
        assert!(matches("É?.txt", "é图.TXT", false));
        assert!(!matches("É?.txt", "é图.TXT", true));
    }

    #[test]
    fn stars_match_literal_stars_inside_names_and_backtrack() {
        assert!(matches("*", "*file", true));
        assert!(matches("*a*.rs", "*name*.rs", true));
        assert!(matches("ab**?*cd", "ab*cd", true));
        assert!(matches("a*bc?d", "abcbcbc*d", true));
        assert!(!matches("a*bc?d", "abcbcd", true));
        assert!(matches("a**", "a", true));
    }

    #[test]
    fn produces_unique_ordered_runs_and_aborts_cancelled_scans() {
        let entries = ["a.rs", "b.RS", "c.txt", "*.rs", "d.rs", "e.rs"].map(|name| FileEntry {
            name: name.into(),
            location: Location::Local(name.into()),
            kind: FileKind::Regular,
            bytes: None,
            modified: None,
            identity: None,
        });
        let patterns = Patterns::compile("*.rs; a.*", false).unwrap();
        let cancel = Cancellation::default();
        let rows = patterns.scan(&entries, &cancel).unwrap();
        assert_eq!(rows.count, 5);
        assert_eq!(rows.runs, [(0, 1), (3, 5)]);
        cancel.cancel();
        assert!(matches!(
            patterns.scan(&entries, &cancel),
            Err(ListError::Cancelled)
        ));
    }
}
