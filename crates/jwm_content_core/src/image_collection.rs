//! Versioned handoff for an explicitly ordered image collection. Native paths
//! travel separately as arguments or GApplication files.

use super::FileVersion;
use std::fmt::Write;

pub const MAX_IMAGES: usize = 128;
pub const CLI_PREFIX: &str = "--jwm-collection=";
pub const HINT_PREFIX: &str = "jwm-image-collection-v1:";

const VERSION_BYTES: usize = 56;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageCollection {
    pub index: usize,
    pub actual: bool,
    pub versions: Vec<FileVersion>,
}

impl ImageCollection {
    pub fn encode(&self) -> String {
        let mut hint = format!("{HINT_PREFIX}{}:{}:", self.index, u8::from(self.actual));
        for version in &self.versions {
            for byte in version.cache_key_bytes() {
                write!(hint, "{byte:02x}").expect("writing to a String is infallible");
            }
        }
        hint
    }

    pub fn decode(hint: &str, count: usize) -> Option<Self> {
        if !(1..=MAX_IMAGES).contains(&count) {
            return None;
        }
        let (index, rest) = hint.strip_prefix(HINT_PREFIX)?.split_once(':')?;
        let index = index.parse::<usize>().ok().filter(|index| *index < count)?;
        let (actual, versions) = rest.split_once(':')?;
        let actual = match actual {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        if versions.len() != count * VERSION_BYTES * 2 {
            return None;
        }
        let versions = versions
            .as_bytes()
            .chunks_exact(VERSION_BYTES * 2)
            .map(decode_version)
            .collect::<Option<_>>()?;
        Some(Self {
            index,
            actual,
            versions,
        })
    }
}

fn decode_version(encoded: &[u8]) -> Option<FileVersion> {
    let mut bytes = [0; VERSION_BYTES];
    for (byte, digit) in bytes.iter_mut().zip(encoded.as_chunks::<2>().0) {
        *byte =
            (char::from(digit[0]).to_digit(16)? * 16 + char::from(digit[1]).to_digit(16)?) as u8;
    }
    let [
        device,
        inode,
        length,
        modified,
        modified_ns,
        changed,
        changed_ns,
    ] = <[[u8; 8]; 7]>::try_from(bytes.as_chunks::<8>().0)
        .ok()?
        .map(u64::from_le_bytes);
    Some(FileVersion {
        device,
        inode,
        length,
        modified: (modified as i64, modified_ns as i64),
        changed: (changed as i64, changed_ns as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_versions_roundtrip_and_malformed_hints_are_rejected() {
        let version = FileVersion {
            device: 1,
            inode: 2,
            length: 3,
            modified: (-50, 123),
            changed: (19, 456),
        };
        let collection = ImageCollection {
            index: 1,
            actual: true,
            versions: vec![
                version,
                FileVersion {
                    inode: 9,
                    ..version
                },
            ],
        };
        let hint = collection.encode();
        assert_eq!(ImageCollection::decode(&hint, 2), Some(collection));
        assert!(ImageCollection::decode(&hint, 1).is_none());
        assert!(ImageCollection::decode(&hint, MAX_IMAGES + 1).is_none());
        assert!(ImageCollection::decode(&format!("{hint}é"), 2).is_none());
        assert!(ImageCollection::decode(&hint.replace(":1:1:", ":2:1:"), 2).is_none());
    }
}
