//! Stable selectors for complete one-based source lines and exact Git paths.

use std::ops::Range;

use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodeLineRange {
    first: u32,
    last: u32,
}

impl CodeLineRange {
    pub fn new(first: u32, last: u32) -> Option<Self> {
        (first > 0 && first <= last).then_some(Self { first, last })
    }

    pub fn first(self) -> u32 {
        self.first
    }

    pub fn last(self) -> u32 {
        self.last
    }

    /// Return the complete lines touched by a nonempty UTF-8 byte selection.
    pub fn covering(text: &str, selection: Range<usize>) -> Option<Self> {
        let selected = text
            .get(selection.clone())
            .filter(|value| !value.is_empty())?;
        let newlines =
            |bytes: &[u8]| u32::try_from(bytes.iter().filter(|byte| **byte == b'\n').count()).ok();
        let first = newlines(&text.as_bytes()[..selection.start])?.checked_add(1)?;
        // A terminal newline belongs to the selected line, not the next one.
        let last = first.checked_add(newlines(&selected.as_bytes()[..selected.len() - 1])?)?;
        Self::new(first, last)
    }

    /// Return the corresponding bytes, preserving LF, CRLF and an unterminated last line.
    pub fn byte_range(self, text: &str) -> Option<Range<usize>> {
        Self::new(self.first, self.last)?;
        let mut offset = 0;
        let mut start = None;
        for (index, line) in text.split_inclusive('\n').enumerate() {
            if index == self.first as usize - 1 {
                start = Some(offset);
            }
            offset += line.len();
            if index == self.last as usize - 1 {
                return start.map(|start| start..offset);
            }
        }
        None
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodeAnchor {
    version: u32,
    lines: CodeLineRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git: Option<GitRevision>,
}

impl CodeAnchor {
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub(crate) fn new(lines: CodeLineRange, git: Option<GitRevision>) -> Self {
        Self {
            version: VERSION,
            lines,
            git,
        }
    }

    pub fn lines(&self) -> CodeLineRange {
        self.lines
    }

    pub fn git(&self) -> Option<&GitRevision> {
        self.git.as_ref()
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.version == VERSION
            && CodeLineRange::new(self.lines.first, self.lines.last).is_some()
            && self.git.as_ref().is_none_or(GitRevision::is_valid)
    }
}

/// A path in the tree of a full commit ID. Paths retain their original bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GitRevision {
    pub(crate) commit: String,
    pub(crate) blob: String,
    pub(crate) repository: Vec<u8>,
    pub(crate) path: Vec<u8>,
    pub(crate) repository_identity: Vec<u8>,
}

impl GitRevision {
    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn repository_bytes(&self) -> &[u8] {
        &self.repository
    }

    pub fn path_bytes(&self) -> &[u8] {
        &self.path
    }

    /// The repository directory relative to the authorized workspace root.
    #[cfg(unix)]
    pub fn repository_path(&self) -> &std::path::Path {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        std::path::Path::new(OsStr::from_bytes(&self.repository))
    }

    /// The original code path relative to the repository directory.
    #[cfg(unix)]
    pub fn path(&self) -> &std::path::Path {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        std::path::Path::new(OsStr::from_bytes(&self.path))
    }

    fn is_valid(&self) -> bool {
        well_formed_oid(&self.commit)
            && well_formed_oid(&self.blob)
            && self.commit.len() == self.blob.len()
            && (self.repository.is_empty() || relative_path(&self.repository))
            && relative_path(&self.path)
            // Recorded through statx. Birth time distinguishes inode reuse.
            && self.repository_identity.len() == 29
            && self.repository_identity[16] == 1
    }
}

pub(crate) fn well_formed_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn relative_path(bytes: &[u8]) -> bool {
    bytes
        .split(|byte| *byte == b'/')
        .all(|part| !matches!(part, b"" | b"." | b".." | b".git") && !part.contains(&0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_keep_original_utf8_blank_lines_and_endings() {
        let source = "甲\r\n\nlet π = 2;\nlast";
        let low = source.find('π').unwrap();
        let high = source.find("last").unwrap();
        let range = CodeLineRange::covering(source, low..high).unwrap();
        assert_eq!(range, CodeLineRange::new(3, 3).unwrap());
        assert_eq!(&source[range.byte_range(source).unwrap()], "let π = 2;\n");
        let range = CodeLineRange::new(1, 2).unwrap();
        assert_eq!(&source[range.byte_range(source).unwrap()], "甲\r\n\n");
        assert!(CodeLineRange::covering(source, low + 1..high).is_none());
        assert!(
            CodeLineRange::new(5, 5)
                .unwrap()
                .byte_range(source)
                .is_none()
        );
        assert!(CodeLineRange::new(0, 1).is_none());
    }
}
