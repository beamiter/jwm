//! Session-local filters. A name bit is about a path in an immutable scope,
//! not a readable photo. A metadata signature can only disprove a match
//! after reopening and checking the full version. It never supplies a hit.
use super::{Field, Fields, FileVersion, Term};
use jwm_content_image::region_credit::{ByteBudget, ByteLease};
use std::sync::LazyLock;

const LIMIT: usize = 1 << 20;
const PAGE: usize = 256;
static BUDGET: LazyLock<ByteBudget> = LazyLock::new(|| ByteBudget::new(64 * 1024 * 1024));

pub(super) struct Names {
    terms: Vec<String>,
    bits: Vec<u64>,
}

impl Names {
    pub(super) fn new(query: &[Term], len: usize) -> Option<Self> {
        if len > LIMIT {
            return None;
        }
        let terms: Vec<_> = query
            .iter()
            .filter(|t| t.field == Field::Name)
            .map(|t| t.value.clone())
            .collect();
        (!terms.is_empty()).then(|| Self {
            terms,
            bits: vec![0; len.div_ceil(64)],
        })
    }

    pub(super) fn covers(&self, query: &[Term]) -> bool {
        self.terms.iter().all(|old| {
            query
                .iter()
                .any(|new| new.field == Field::Name && new.value.contains(old))
        })
    }

    pub(super) fn record(&mut self, i: usize) {
        self.bits[i / 64] |= 1 << (i % 64);
    }

    pub(super) fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.bits.iter().enumerate().flat_map(|(block, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let index = block * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(index)
            })
        })
    }
}

// Five field-presence bits, then 59 shared trigram buckets. No query may
// require a bit unless *every* matching projection must contain it. Short
// strings, collisions and saturated signatures fall through to exact matching.
fn grams(value: &str) -> u64 {
    value.as_bytes().windows(3).fold(0, |mask, w| {
        let key = u32::from_le_bytes([w[0], w[1], w[2], 0]);
        let bucket = (u64::from(key.wrapping_mul(0x9e37_79b9)) * 59) >> 32;
        mask | (1 << (5 + bucket))
    })
}

pub(super) fn required(field: Field, value: &str) -> u64 {
    let present = match field {
        Field::Name => return 0,
        Field::Any => 0,
        Field::Camera => 1,
        Field::Lens => 2,
        Field::Date => 4,
        Field::Gps => 8,
        Field::Icc => 16,
    };
    if matches!(field, Field::Gps | Field::Icc) && value == "yes" {
        return present;
    }
    present | grams(value)
}

fn signature(fields: &Fields) -> u64 {
    [
        &fields.camera,
        &fields.lens,
        &fields.date,
        &fields.gps,
        &fields.icc,
    ]
    .into_iter()
    .enumerate()
    .filter(|(_, s)| !s.is_empty())
    .fold(0, |mask, (bit, value)| mask | (1 << bit) | grams(value))
}

// None is the unpopulated state, even if every metadata field was empty.
// Use an explicit occupancy bitmap to keep each slot at 64 bytes.
#[derive(Clone, Copy)]
struct Entry {
    version: FileVersion,
    mask: u64,
}

struct Page {
    entries: Box<[Entry]>,
    occupied: [u64; PAGE / 64],
    _lease: ByteLease,
}

#[derive(Default)]
pub(super) struct Metadata(Vec<Option<Page>>);

impl Metadata {
    pub(super) fn get(&self, i: usize, version: FileVersion) -> Option<u64> {
        let page = self.0.get(i / PAGE)?.as_ref()?;
        let offset = i % PAGE;
        let entry = page.entries[offset];
        (page.occupied[offset / 64] & (1 << (offset % 64)) != 0 && entry.version == version)
            .then_some(entry.mask)
    }

    pub(super) fn record(&mut self, i: usize, version: FileVersion, fields: &Fields) {
        if i >= LIMIT || self.get(i, version).is_some() {
            return;
        }
        let block = i / PAGE;
        if self.0.len() <= block {
            self.0.resize_with(block + 1, || None);
        }
        let entry = Entry {
            version,
            mask: signature(fields),
        };
        if self.0[block].is_none() {
            let Some(lease) = BUDGET.reserve(&[size_of::<[Entry; PAGE]>() as u64]) else {
                return;
            };
            self.0[block] = Some(Page {
                entries: vec![entry; PAGE].into_boxed_slice(),
                occupied: [0; PAGE / 64],
                _lease: lease,
            });
        }
        let page = self.0[block].as_mut().unwrap();
        let offset = i % PAGE;
        page.entries[offset] = entry;
        page.occupied[offset / 64] |= 1 << (offset % 64);
    }
}

#[cfg(test)]
mod tests {
    use super::super::terms;
    use super::*;

    #[test]
    fn no_matching_substring_or_presence_predicate_is_pruned() {
        let fields = Fields {
            camera: "花-σ-İ-camera".to_lowercase(),
            lens: "35 mm".into(),
            date: "2024-02-29".into(),
            gps: "-33.500000,149.000000".into(),
            icc: "rgb".into(),
            summary: String::new(),
        };
        let mask = signature(&fields);
        let mut probes = terms("gps:yes icc:yes camera:花 i̇ date:02 lens:35 gps:-33 icc:r");
        for text in [
            &fields.camera,
            &fields.lens,
            &fields.date,
            &fields.gps,
            &fields.icc,
        ] {
            for (start, _) in text.char_indices() {
                for (end, c) in text.char_indices().filter(|(end, _)| *end >= start) {
                    let value = &text[start..end + c.len_utf8()];
                    for field in [
                        Field::Any,
                        Field::Camera,
                        Field::Lens,
                        Field::Date,
                        Field::Gps,
                        Field::Icc,
                    ] {
                        probes.push(Term {
                            field,
                            value: value.into(),
                            required: required(field, value),
                        });
                    }
                }
            }
        }
        for probe in probes {
            if fields.matches(&probe) {
                assert_eq!(
                    probe.required & !mask,
                    0,
                    "{:?} {}",
                    probe.field,
                    probe.value
                );
            }
        }
    }

    #[test]
    fn name_bitmap_requires_all_old_predicates_and_is_bounded() {
        let mut names = Names::new(&terms("name:tak name:jpg camera:model"), LIMIT).unwrap();
        for i in [0, 63, 64, 511, 512, LIMIT - 1] {
            names.record(i);
        }
        assert_eq!(
            names.indices().collect::<Vec<_>>(),
            [0, 63, 64, 511, 512, LIMIT - 1]
        );
        assert!(names.covers(&terms("name:TAKE name:.jpg")));
        assert!(!names.covers(&terms("name:take jpg")));
        assert!(!names.covers(&terms("name:ta name:jpg")));
        assert!(Names::new(&terms("name:x"), LIMIT + 1).is_none());
        assert!(Names::new(&terms("gps:yes icc:yes"), LIMIT).is_none());
    }
}
