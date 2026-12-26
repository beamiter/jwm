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

/// The offer list is intentionally bounded independently of the complete counts.
pub const MAX_SELECTABLE_OFFERS: usize = 128;
pub const MAX_OFFERS_JSON_BYTES: usize = 4 * 1024 * 1024;

/// An advisory list only: even a peer-only leaf may collide with a local directory.
#[derive(Debug, PartialEq, Eq)]
pub struct PreviewOffers {
    pub counts: PreviewCounts,
    pub offers_total: usize,
    pub offers_omitted: usize,
    pub offers: Vec<super::SelectableNoteOffer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferLine {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OffersLine {
    schema: u8,
    preview_only: bool,
    counts: PreviewCounts,
    offers_total: usize,
    offers_omitted: usize,
    offers: Vec<OfferLine>,
}

/// Decode a complete advisory offer receipt. The worker must independently
/// observe EOF and a successful child exit and revalidate the notebook scope.
/// Never use an omitted path or summary count as a selectable offer.
pub fn decode_preview_offers(bytes: &[u8]) -> Result<PreviewOffers, PreviewSummaryError> {
    use super::{
        ManifestEntry, SelectableNoteOffer,
        wire::{MAX_NOTE_BYTES, MAX_NOTEBOOK_BYTES, valid_leaf},
    };
    use PreviewSummaryError::{Incomplete, Invalid, TooLarge};
    if bytes.len() > MAX_OFFERS_JSON_BYTES {
        return Err(TooLarge);
    }
    let line = bytes.strip_suffix(b"\n").ok_or(Incomplete)?;
    if line.contains(&b'\n') || line.contains(&b'\r') {
        return Err(Invalid);
    }
    let receipt: OffersLine = serde_json::from_slice(line).map_err(|_| Invalid)?;
    if receipt.schema != 1
        || !receipt.preview_only
        || !receipt.counts.valid()
        || receipt.offers_total > receipt.counts.peer_only as usize
        || receipt.offers.len() != receipt.offers_total.min(MAX_SELECTABLE_OFFERS)
        || receipt.offers_omitted != receipt.offers_total - receipt.offers.len()
    {
        return Err(Invalid);
    }
    let mut offers: Vec<SelectableNoteOffer> = Vec::with_capacity(receipt.offers.len());
    let mut total_bytes = 0u64;
    for row in receipt.offers {
        if !valid_leaf(&row.path)
            || row.bytes > MAX_NOTE_BYTES
            || offers.last().is_some_and(|last| last.path >= row.path)
            || row.sha256.len() != 64
            || !row
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Invalid);
        }
        total_bytes += row.bytes;
        if total_bytes > MAX_NOTEBOOK_BYTES {
            return Err(Invalid);
        }
        let mut digest = [0; 32];
        for (i, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&row.sha256[i * 2..i * 2 + 2], 16).map_err(|_| Invalid)?;
        }
        offers.push(SelectableNoteOffer {
            path: row.path,
            offered: ManifestEntry {
                bytes: row.bytes,
                digest,
            },
        });
    }
    Ok(PreviewOffers {
        counts: receipt.counts,
        offers_total: receipt.offers_total,
        offers_omitted: receipt.offers_omitted,
        offers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(total: usize) -> serde_json::Value {
        let offers: Vec<_> = (0..total.min(MAX_SELECTABLE_OFFERS))
            .map(|n| {
                serde_json::json!({
                    "path": format!("{n:04} 研究.md"), "bytes": n, "sha256": "ab".repeat(32)
                })
            })
            .collect();
        serde_json::json!({"schema":1,"preview_only":true,"counts": {"identical":1,"local_only":2,"peer_only":total+1,"different":0,"path_conflict":0}, "offers_total":total,"offers_omitted":total-offers.len(),"offers":offers})
    }

    fn line(value: &serde_json::Value) -> Vec<u8> {
        let mut data = serde_json::to_vec(value).unwrap();
        data.push(b'\n');
        data
    }

    #[test]
    fn offers_preserve_exact_order_bytes_digest_and_explicit_overflow() {
        for total in [0, 1, 128, 129] {
            let encoded = line(&receipt(total));
            let got = decode_preview_offers(&encoded).unwrap();
            assert_eq!(got.offers_total, total);
            assert_eq!(got.offers_omitted, total.saturating_sub(128));
            assert_eq!(got.counts.peer_only as usize, total + 1);
            assert_eq!(got.offers.len(), total.min(128));
            for (n, offer) in got.offers.iter().enumerate() {
                assert_eq!(offer.path, format!("{n:04} 研究.md"));
                assert_eq!(offer.offered.bytes, n as u64);
                assert_eq!(offer.offered.digest, [0xab; 32]);
            }
            assert!(decode_preview_offers(&encoded[..encoded.len() - 1]).is_err());
        }
    }

    #[test]
    fn offers_refuse_malformed_receipts_without_partial_selection() {
        use serde_json::json;
        let good = receipt(2);
        let mut bad = Vec::new();
        for (key, value) in [
            ("schema", json!(2)),
            ("preview_only", json!(false)),
            ("offers_total", json!(3)),
            ("offers_omitted", json!(1)),
            ("unknown", json!(true)),
        ] {
            let mut v = good.clone();
            v[key] = value;
            bad.push(v);
        }
        for (key, value) in [
            ("path", json!("../escape.md")),
            ("path", json!(".hidden.md")),
            ("path", json!("nested/n.md")),
            ("path", json!("n.html")),
            ("path", json!("0001 研究.md")),
            ("bytes", json!(8 * 1024 * 1024 + 1)),
            ("sha256", json!("ab".repeat(31))),
            ("sha256", json!("AB".repeat(32))),
            ("sha256", json!("zz".repeat(32))),
            ("extra", json!(1)),
        ] {
            let mut v = good.clone();
            v["offers"][0][key] = value;
            bad.push(v);
        }
        let mut v = good.clone();
        v["offers"].as_array_mut().unwrap().swap(0, 1);
        bad.push(v);
        let mut v = good.clone();
        v["counts"]["peer_only"] = json!(1);
        bad.push(v);
        let mut v = receipt(129);
        v["offers"].as_array_mut().unwrap().pop();
        v["offers_omitted"] = json!(2);
        bad.push(v);
        let mut v = receipt(9);
        for row in v["offers"].as_array_mut().unwrap() {
            row["bytes"] = json!(8 * 1024 * 1024);
        }
        bad.push(v);
        for v in bad {
            assert_eq!(
                decode_preview_offers(&line(&v)),
                Err(PreviewSummaryError::Invalid)
            );
        }
        let encoded = String::from_utf8(line(&good)).unwrap();
        for bad in [
            encoded.replace("\"schema\":1", "\"schema\":1,\"schema\":1"),
            encoded.clone() + &encoded,
            encoded.replace("\"bytes\":0", "\"bytes\":0,\"bytes\":0"),
        ] {
            assert!(decode_preview_offers(bad.as_bytes()).is_err());
        }
        assert_eq!(
            decode_preview_offers(&vec![b' '; MAX_OFFERS_JSON_BYTES + 1]),
            Err(PreviewSummaryError::TooLarge)
        );
    }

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
