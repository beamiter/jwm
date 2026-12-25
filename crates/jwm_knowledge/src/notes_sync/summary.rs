//! Compact advisory result for a desktop preview without disclosing path names.
//! Only a successful, complete paired observation may be summarized.
use super::{FirstSyncKind, OwnedFirstSyncEntry, wire::MAX_ENTRIES};
use serde::{Deserialize, Serialize};

/// Maximum serialized desktop summary, including the trailing newline.
pub const MAX_PREVIEW_SUMMARY_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewCounts {
    pub identical: u32,
    pub local_only: u32,
    pub peer_only: u32,
    pub different: u32,
    pub path_conflict: u32,
}

impl PreviewCounts {
    pub fn total(&self) -> u64 {
        u64::from(self.identical)
            + u64::from(self.local_only)
            + u64::from(self.peer_only)
            + u64::from(self.different)
            + u64::from(self.path_conflict)
    }

    fn valid(&self) -> bool {
        let shared = u64::from(self.identical) + u64::from(self.different);
        let limit = MAX_ENTRIES as u64;
        self.total() + shared <= 2 * limit
            && shared + u64::from(self.local_only) <= limit
            && shared + u64::from(self.peer_only) <= limit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    schema: u8,
    preview_only: bool,
    counts: PreviewCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSummaryError {
    TooLarge,
    Invalid,
    Incomplete,
}

/// Encode the union of two complete inventories. A path conflict counts each
/// distinct observed path once. These are not transfer or deletion counts.
pub fn encode_preview_summary(
    entries: &[OwnedFirstSyncEntry],
) -> Result<Vec<u8>, PreviewSummaryError> {
    if entries.len() > 2 * MAX_ENTRIES {
        return Err(PreviewSummaryError::TooLarge);
    }
    let mut counts = PreviewCounts::default();
    for entry in entries {
        *match entry.kind {
            FirstSyncKind::Identical => &mut counts.identical,
            FirstSyncKind::LocalOnly => &mut counts.local_only,
            FirstSyncKind::PeerOnly => &mut counts.peer_only,
            FirstSyncKind::Different => &mut counts.different,
            FirstSyncKind::PathConflict => &mut counts.path_conflict,
        } += 1;
    }
    if !counts.valid() {
        return Err(PreviewSummaryError::Invalid);
    }
    let mut bytes = serde_json::to_vec(&Summary {
        schema: 1,
        preview_only: true,
        counts,
    })
    .map_err(|_| PreviewSummaryError::Invalid)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_PREVIEW_SUMMARY_BYTES {
        return Err(PreviewSummaryError::TooLarge);
    }
    Ok(bytes)
}

/// A complete, bounded JSON line is required, as is a separate child exit-0
/// and EOF check by the caller. Never treat incomplete bytes as empty counts.
pub fn decode_preview_summary(bytes: &[u8]) -> Result<PreviewCounts, PreviewSummaryError> {
    if bytes.len() > MAX_PREVIEW_SUMMARY_BYTES {
        return Err(PreviewSummaryError::TooLarge);
    }
    let line = bytes
        .strip_suffix(b"\n")
        .ok_or(PreviewSummaryError::Incomplete)?;
    if line.contains(&b'\n') || line.contains(&b'\r') {
        return Err(PreviewSummaryError::Invalid);
    }
    let summary: Summary =
        serde_json::from_slice(line).map_err(|_| PreviewSummaryError::Invalid)?;
    if summary.schema != 1 || !summary.preview_only || !summary.counts.valid() {
        return Err(PreviewSummaryError::Invalid);
    }
    Ok(summary.counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_summary_has_all_five_classes_and_no_path() {
        let entries: Vec<_> = [
            FirstSyncKind::Identical,
            FirstSyncKind::LocalOnly,
            FirstSyncKind::PeerOnly,
            FirstSyncKind::Different,
            FirstSyncKind::PathConflict,
            FirstSyncKind::PathConflict,
        ]
        .into_iter()
        .map(|kind| OwnedFirstSyncEntry {
            path: "private/研究.md".into(),
            kind,
        })
        .collect();
        let encoded = encode_preview_summary(&entries).unwrap();
        assert!(!String::from_utf8_lossy(&encoded).contains("private"));
        let counts = decode_preview_summary(&encoded).unwrap();
        assert_eq!(
            counts,
            PreviewCounts {
                identical: 1,
                local_only: 1,
                peer_only: 1,
                different: 1,
                path_conflict: 2
            }
        );
        assert_eq!(counts.total(), 6);
        let empty = encode_preview_summary(&[]).unwrap();
        assert_eq!(decode_preview_summary(&empty).unwrap().total(), 0);
        for prefix in 0..encoded.len() {
            assert!(decode_preview_summary(&encoded[..prefix]).is_err());
        }
    }

    #[test]
    fn refuses_unknown_partial_duplicate_or_impossible_summary() {
        let good = String::from_utf8(encode_preview_summary(&[]).unwrap()).unwrap();
        for bad in [
            good.replace("\"schema\":1", "\"schema\":2"),
            good.replace("\"preview_only\":true", "\"preview_only\":false"),
            good.replace(
                "\"preview_only\":true",
                "\"preview_only\":true,\"entries\":[]",
            ),
            good.replace("\"identical\":0", "\"identical\":0,\"identical\":0"),
            good.replace("\"identical\":0,", ""),
            good.replace("\"different\":0", "\"different\":16385"),
            good.replace("\"local_only\":0", "\"local_only\":-1"),
            good.replace("\"identical\":0", "\"identical\":4294967296"),
            good.clone() + &good,
        ] {
            assert!(decode_preview_summary(bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(
            decode_preview_summary(&[b' '; MAX_PREVIEW_SUMMARY_BYTES + 1]),
            Err(PreviewSummaryError::TooLarge)
        );
    }
}
