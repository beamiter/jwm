//! Read-only first-pair preview. No common receipt is inferred, and no
//! observation authorizes publication, even when the peer has no note.
use super::{CompleteManifest, IdentityError, ReplicaIdentity, verify_identity_pair};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirstSyncKind {
    Identical,
    LocalOnly,
    PeerOnly,
    Different,
    /// One observed note is an ancestor of another on the opposite replica.
    PathConflict,
}

#[derive(Debug, Eq, PartialEq)]
pub struct FirstSyncEntry<'a> {
    pub path: &'a str,
    pub kind: FirstSyncKind,
}

fn conflicts(path: &str, other: &CompleteManifest) -> bool {
    let entries = other.entries();
    if path
        .match_indices('/')
        .any(|(end, _)| entries.contains_key(&path[..end]))
    {
        return true;
    }
    let prefix = format!("{path}/");
    entries
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(name, _)| name.starts_with(&prefix))
}

/// Compare two complete v3 inventories for an explicitly trusted new pair,
/// with no presumed common base. The caller must obtain observations on the
/// authenticated channels while both replica guards are held; identities
/// alone cannot prove this. An absent entry means no *observed note* under
/// the inventory scope, not a free destination path (e.g. empty directories
/// are not listed). Never use this preview to overwrite or delete a file.
pub fn preview_first_sync<'a>(
    expected: (ReplicaIdentity, ReplicaIdentity),
    observed: (ReplicaIdentity, ReplicaIdentity),
    local: &'a CompleteManifest,
    peer: &'a CompleteManifest,
) -> Result<Vec<FirstSyncEntry<'a>>, IdentityError> {
    verify_identity_pair(expected, observed)?;
    let paths: BTreeSet<&str> = local
        .entries()
        .keys()
        .chain(peer.entries().keys())
        .map(String::as_str)
        .collect();
    Ok(paths
        .into_iter()
        .map(|path| {
            use FirstSyncKind::*;
            let kind = match (local.entries().get(path), peer.entries().get(path)) {
                (Some(a), Some(b)) if a == b => Identical,
                (Some(_), Some(_)) => Different,
                (Some(_), None) if conflicts(path, peer) => PathConflict,
                (None, Some(_)) if conflicts(path, local) => PathConflict,
                (Some(_), None) => LocalOnly,
                (None, Some(_)) => PeerOnly,
                (None, None) => unreachable!("path came from the union of the two inventories"),
            };
            FirstSyncEntry { path, kind }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes_sync::decode_manifest_frame;

    fn identity(a: u8, b: u8) -> ReplicaIdentity {
        let mut raw = [a; 32];
        raw[16..].fill(b);
        ReplicaIdentity::decode(&raw).unwrap()
    }

    fn manifest(entries: &[(&str, u64, u8)]) -> CompleteManifest {
        let mut body = (entries.len() as u32).to_be_bytes().to_vec();
        for (name, size, hash) in entries {
            body.extend_from_slice(&(name.len() as u16).to_be_bytes());
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&size.to_be_bytes());
            body.extend_from_slice(&[*hash; 32]);
        }
        let mut frame = vec![b'M'];
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        decode_manifest_frame(&frame).unwrap()
    }

    #[test]
    fn preview_is_symmetric_except_for_direction_and_never_chooses_a_conflict() {
        use FirstSyncKind::*;
        let a = manifest(&[
            ("研究/笔记.md", 9, 1),
            ("same.md", 4, 2),
            ("local.txt", 0, 3),
            ("length.md", 1, 7),
            ("a.md", 1, 5),
            ("b.md/child.md", 2, 6),
            ("prefix.md", 2, 8),
        ]);
        let b = manifest(&[
            ("研究/笔记.md", 9, 9),
            ("same.md", 4, 2),
            ("peer.txt", 0, 4),
            ("length.md", 2, 7),
            ("a.md/nested/one.md", 1, 5),
            ("a.md/nested/two.md", 1, 6),
            ("b.md", 2, 6),
            ("prefix.md-other/child.md", 1, 9),
        ]);
        let pair = (identity(1, 2), identity(3, 4));
        let entries = preview_first_sync(pair, pair, &a, &b).unwrap();
        let observed: Vec<_> = entries.iter().map(|e| (e.path, e.kind)).collect();
        assert_eq!(
            observed,
            [
                ("a.md", PathConflict),
                ("a.md/nested/one.md", PathConflict),
                ("a.md/nested/two.md", PathConflict),
                ("b.md", PathConflict),
                ("b.md/child.md", PathConflict),
                ("length.md", Different),
                ("local.txt", LocalOnly),
                ("peer.txt", PeerOnly),
                ("prefix.md", LocalOnly),
                ("prefix.md-other/child.md", PeerOnly),
                ("same.md", Identical),
                ("研究/笔记.md", Different),
            ]
        );
        let reverse = (pair.1, pair.0);
        let reversed = preview_first_sync(reverse, reverse, &b, &a).unwrap();
        for (x, y) in entries.iter().zip(reversed) {
            assert_eq!(x.path, y.path);
            assert_eq!(
                y.kind,
                match x.kind {
                    LocalOnly => PeerOnly,
                    PeerOnly => LocalOnly,
                    other => other,
                }
            );
        }
    }

    #[test]
    fn trusted_empty_is_visible_but_a_mismatched_pair_cannot_preview() {
        let empty = manifest(&[]);
        let notes = manifest(&[("note.md", 4, 1)]);
        let pair = (identity(1, 2), identity(3, 4));
        assert!(
            preview_first_sync(pair, pair, &empty, &empty)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            preview_first_sync(pair, pair, &empty, &notes).unwrap(),
            [FirstSyncEntry {
                path: "note.md",
                kind: FirstSyncKind::PeerOnly
            }]
        );
        assert_eq!(
            preview_first_sync(pair, (pair.1, pair.0), &empty, &notes),
            Err(IdentityError::Mismatch)
        );
        let clone = (pair.0, identity(5, 2));
        assert_eq!(
            preview_first_sync(clone, clone, &empty, &empty),
            Err(IdentityError::SameReplica)
        );
    }
}
