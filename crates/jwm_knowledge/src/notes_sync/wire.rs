//! Decode exactly one complete inventory frame from a v2 locked session.
//! The caller must separately authenticate the provisioned replica and hold
//! its lock. No protocol frame is a permission to transfer or write.
use super::NoteDigest;
use std::{collections::BTreeMap, path::Path};

pub const MAX_MANIFEST_PAYLOAD: usize = 4 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 4096;
pub(super) const MAX_ENTRIES: usize = 16_384;
pub(super) const MAX_DIRECTORY_DEPTH: usize = 16;
pub(super) const MAX_NOTE_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_NOTEBOOK_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestEntry {
    pub bytes: u64,
    pub digest: NoteDigest,
}

/// An observed, complete inventory, not a durable receipt or replica ID.
/// Error paths never produce this value, even if some valid entries arrived.
#[derive(Debug, Eq, PartialEq)]
pub struct CompleteManifest(BTreeMap<String, ManifestEntry>);

impl CompleteManifest {
    pub fn entries(&self) -> &BTreeMap<String, ManifestEntry> {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestDecodeError {
    Incomplete,
    Invalid,
    TooLarge,
}

use ManifestDecodeError::*;

fn fixed<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], ManifestDecodeError> {
    let (head, tail) = input.split_first_chunk::<N>().ok_or(Incomplete)?;
    *input = tail;
    Ok(*head)
}

pub(super) fn supported_note(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["md", "markdown", "txt"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}

#[cfg(all(target_os = "linux", feature = "local"))]
pub(super) fn valid_leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PATH_BYTES
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
        && supported_note(Path::new(name))
}

fn valid_path(path: &str) -> bool {
    let mut count = 0;
    for part in path.split('/') {
        count += 1;
        // The wire is Linux-relative UTF-8 components, not a shell string.
        // Reject dot, dot-dot, hidden entries, absolute paths and empty components.
        if part.is_empty() || part.starts_with('.') || part.contains('\0') {
            return false;
        }
    }
    count <= MAX_DIRECTORY_DEPTH + 1 && supported_note(Path::new(path))
}

/// Require the exact response bytes, including marker, declared length and
/// count. Any disconnect, excess, duplicate path or out-of-scope entry is
/// unknown inventory, never a successful empty listing.
pub fn decode_manifest_frame(frame: &[u8]) -> Result<CompleteManifest, ManifestDecodeError> {
    let mut input = frame;
    if fixed::<1>(&mut input)? != *b"M" {
        return Err(Invalid);
    }
    let length = u32::from_be_bytes(fixed(&mut input)?) as usize;
    if length > MAX_MANIFEST_PAYLOAD {
        return Err(TooLarge);
    }
    if input.len() < length {
        return Err(Incomplete);
    }
    if input.len() != length {
        return Err(Invalid);
    }
    let count = u32::from_be_bytes(fixed(&mut input)?) as usize;
    if count > MAX_ENTRIES {
        return Err(TooLarge);
    }
    let mut entries = BTreeMap::new();
    let mut total = 0u64;
    for _ in 0..count {
        let path_len = u16::from_be_bytes(fixed(&mut input)?) as usize;
        if path_len > MAX_PATH_BYTES {
            return Err(TooLarge);
        }
        if path_len == 0 {
            return Err(Invalid);
        }
        let (path, tail) = input.split_at_checked(path_len).ok_or(Incomplete)?;
        input = tail;
        let path = std::str::from_utf8(path).map_err(|_| Invalid)?;
        if !valid_path(path) || entries.contains_key(path) {
            return Err(Invalid);
        }
        let bytes = u64::from_be_bytes(fixed(&mut input)?);
        if bytes > MAX_NOTE_BYTES {
            return Err(TooLarge);
        }
        total = total.checked_add(bytes).ok_or(TooLarge)?;
        if total > MAX_NOTEBOOK_BYTES {
            return Err(TooLarge);
        }
        let digest = fixed(&mut input)?;
        entries.insert(path.to_owned(), ManifestEntry { bytes, digest });
    }
    if !input.is_empty() {
        return Err(Invalid);
    }
    // A complete tree cannot have a file and a descendant of that same file.
    // Check after decoding so the check does not depend on sender ordering.
    for path in entries.keys() {
        if path
            .match_indices('/')
            .any(|(end, _)| entries.contains_key(&path[..end]))
        {
            return Err(Invalid);
        }
    }
    Ok(CompleteManifest(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(entries: &[(&[u8], u64, NoteDigest)]) -> Vec<u8> {
        let mut p = (entries.len() as u32).to_be_bytes().to_vec();
        for (path, bytes, digest) in entries {
            p.extend_from_slice(&(path.len() as u16).to_be_bytes());
            p.extend_from_slice(path);
            p.extend_from_slice(&bytes.to_be_bytes());
            p.extend_from_slice(digest);
        }
        let mut f = vec![b'M'];
        f.extend_from_slice(&(p.len() as u32).to_be_bytes());
        f.extend(p);
        f
    }

    #[test]
    fn exact_empty_and_nested_unicode_are_distinguishable_from_no_reply() {
        assert!(
            decode_manifest_frame(&frame(&[]))
                .unwrap()
                .entries()
                .is_empty()
        );
        assert_eq!(decode_manifest_frame(&[]), Err(Incomplete));
        let bytes = frame(&[
            ("研究/笔记.md".as_bytes(), 18, [5; 32]),
            (b"README.TXT", 0, [8; 32]),
        ]);
        let actual = decode_manifest_frame(&bytes).unwrap();
        assert_eq!(actual.entries().len(), 2);
        assert_eq!(
            actual.entries()["研究/笔记.md"],
            ManifestEntry {
                bytes: 18,
                digest: [5; 32]
            }
        );
        assert_eq!(actual.entries()["README.TXT"].bytes, 0);
        for i in 0..bytes.len() {
            assert_eq!(
                decode_manifest_frame(&bytes[..i]),
                Err(Incomplete),
                "prefix {i}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_noncanonical_escape_and_out_of_scope_paths() {
        for path in [
            b"".as_slice(),
            b"/x.md",
            b"../x.md",
            b"a/../x.md",
            b"./x.md",
            b"x//y.md",
            b".hidden/x.md",
            b"a.md/",
            b"picture.png",
            b"x\0.md",
            b"\xff.md",
        ] {
            assert_eq!(
                decode_manifest_frame(&frame(&[(path, 1, [0; 32])])),
                Err(Invalid)
            );
        }
        assert_eq!(
            decode_manifest_frame(&frame(&[(b"a.md", 1, [0; 32]), (b"a.md", 2, [1; 32])])),
            Err(Invalid)
        );
        for names in [
            [b"a.md".as_slice(), b"a.md/child.md"],
            [b"a.md/child.md".as_slice(), b"a.md"],
        ] {
            assert_eq!(
                decode_manifest_frame(&frame(&[(names[0], 0, [0; 32]), (names[1], 0, [0; 32])])),
                Err(Invalid)
            );
        }
        let deep = format!("{}note.md", "a/".repeat(MAX_DIRECTORY_DEPTH + 1));
        assert_eq!(
            decode_manifest_frame(&frame(&[(deep.as_bytes(), 0, [0; 32])])),
            Err(Invalid)
        );
    }

    #[test]
    fn exact_capacity_and_larger_notebook_never_become_empty_inventory() {
        let names: Vec<_> = (0..9).map(|i| format!("{i}.md")).collect();
        let entries: Vec<_> = names
            .iter()
            .map(|p| (p.as_bytes(), MAX_NOTE_BYTES, [1; 32]))
            .collect();
        assert_eq!(
            decode_manifest_frame(&frame(&entries[..8]))
                .unwrap()
                .entries()
                .len(),
            8
        );
        assert_eq!(decode_manifest_frame(&frame(&entries)), Err(TooLarge));
        assert_eq!(
            decode_manifest_frame(&frame(&[(b"a.md", MAX_NOTE_BYTES + 1, [1; 32])])),
            Err(TooLarge)
        );
        let mut too_long = vec![b'a'; MAX_PATH_BYTES];
        too_long.extend_from_slice(b".md");
        assert_eq!(
            decode_manifest_frame(&frame(&[(&too_long, 0, [0; 32])])),
            Err(TooLarge)
        );
        let mut excessive = vec![b'M'];
        excessive.extend_from_slice(&((MAX_MANIFEST_PAYLOAD + 1) as u32).to_be_bytes());
        assert_eq!(decode_manifest_frame(&excessive), Err(TooLarge));
        let mut too_many = frame(&[]);
        too_many[5..9].copy_from_slice(&((MAX_ENTRIES + 1) as u32).to_be_bytes());
        assert_eq!(decode_manifest_frame(&too_many), Err(TooLarge));
    }

    #[test]
    fn rejects_trailing_and_false_count_without_partial_success() {
        let mut bytes = frame(&[(b"a.md", 3, [2; 32])]);
        bytes.push(0);
        assert_eq!(decode_manifest_frame(&bytes), Err(Invalid));
        bytes.pop();
        bytes[5..9].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(decode_manifest_frame(&bytes), Err(Invalid));
        bytes[5..9].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(decode_manifest_frame(&bytes), Err(Incomplete));
    }
}
